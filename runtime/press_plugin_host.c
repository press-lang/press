/* Press plugin host runtime implementation, protocol version 1.
 *
 * See press_plugin_host.h for the boundary and press-rs-lib/PROTOCOL.md for the
 * wire format. The failure policy is what callers depend on: every plugin
 * problem becomes a Press error value at the call site. A plugin that is
 * missing, hung, crashed, or speaking nonsense must never abort, hang, or
 * corrupt the Press program that called it.
 */
#define _GNU_SOURCE

#include "press_plugin_host.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* ---- press_val encoding: mirrors press/src/value.rs -------------------- */

#define PP_TAG_ERROR 0x0u
#define PP_TAG_NULL 0x1u
#define PP_TAG_BOOL_FALSE 0x2u
#define PP_TAG_BOOL_TRUE 0x3u
#define PP_TAG_STR 0x4u
#define PP_TAG_ARRAY 0x5u
#define PP_TAG_FOREIGN 0x6u
#define PP_TAG_CELL 0x7u

#define PP_NAN_MASK 0x7FF8000000000000ull
#define PP_TAG_MASK 0x000F000000000000ull
#define PP_PAYLOAD_MASK 0x0000FFFFFFFFFFFFull

static const press_val PP_CANONICAL_NAN = 0x7FF8000000000000ull;

static press_val pp_encode(uint64_t tag, uint64_t payload)
{
    return (press_val)(PP_NAN_MASK | ((((tag + 8) & 0xF) << 48)) | (payload & PP_PAYLOAD_MASK));
}

static int pp_is_number(press_val v) { return (v & PP_NAN_MASK) != PP_NAN_MASK; }
static uint64_t pp_tag(press_val v) { return ((((v & PP_TAG_MASK) >> 48) - 8) & 0xF); }
static uint64_t pp_payload(press_val v) { return v & PP_PAYLOAD_MASK; }

/* ---- Configuration limits ---------------------------------------------- */

#define PP_MAX_PLUGINS 16
#define PP_MAX_CALLBACKS 256
#define PP_MAX_PENDING 16
#define PP_SHUTDOWN_MS 2000
#define PP_HELLO_MS 10000

/* ---- Forward declarations --------------------------------------------- */

struct pp_plugin;

static void pp_stop(struct pp_plugin *pp);
static press_val pp_wait(struct pp_plugin *pp, uint64_t want, uint64_t idle_ms);
static press_val pp_error(const char *message);
static press_val pp_tagged_error(const char *tag, const char *detail);
static int pp_write_frame(int fd, const uint8_t *payload, size_t len);
static int pp_read_frame(int fd, uint8_t **payload, size_t *len);

/* ---- Small dynamic byte buffer ---------------------------------------- */

struct pp_buf
{
    uint8_t *data;
    size_t len;
    size_t cap;
    const char *err; /* first failure: allocation, or a value that cannot cross */
};

static int pp_reserve(struct pp_buf *b, size_t extra)
{
    if (b->err)
        return 0;
    if (b->len + extra <= b->cap)
        return 1;
    size_t cap = b->cap ? b->cap : 256;
    while (cap < b->len + extra)
        cap *= 2;
    if (cap > PRESS_MAX_FRAME)
    {
        b->err = "argument is larger than the protocol frame limit";
        return 0;
    }
    uint8_t *grown = (uint8_t *)realloc(b->data, cap);
    if (!grown)
    {
        b->err = "out of memory building a plugin frame";
        return 0;
    }
    b->data = grown;
    b->cap = cap;
    return 1;
}

static void pp_put_u8(struct pp_buf *b, uint8_t v)
{
    if (pp_reserve(b, 1))
        b->data[b->len++] = v;
}

static void pp_put_u32(struct pp_buf *b, uint32_t v)
{
    if (!pp_reserve(b, 4))
        return;
    b->data[b->len++] = (uint8_t)(v >> 24);
    b->data[b->len++] = (uint8_t)(v >> 16);
    b->data[b->len++] = (uint8_t)(v >> 8);
    b->data[b->len++] = (uint8_t)v;
}

static void pp_put_u64(struct pp_buf *b, uint64_t v)
{
    if (!pp_reserve(b, 8))
        return;
    for (int i = 7; i >= 0; --i)
        b->data[b->len++] = (uint8_t)(v >> (i * 8));
}

static void pp_put_bytes(struct pp_buf *b, const uint8_t *p, size_t n)
{
    if (!pp_reserve(b, n))
        return;
    memcpy(b->data + b->len, p, n);
    b->len += n;
}

static void pp_put_string(struct pp_buf *b, const char *s, size_t n)
{
    pp_put_u32(b, (uint32_t)n);
    pp_put_bytes(b, (const uint8_t *)s, n);
}

/* Encode one press_val onto the wire. Returns 0 for value kinds that cannot
 * cross a process boundary (arrays, foreign handles, cells). */
static int pp_put_value(struct pp_buf *b, press_val v)
{
    if (pp_is_number(v))
    {
        pp_put_u8(b, PRESS_W_NUMBER);
        pp_put_u64(b, v);
        return 1;
    }
    switch (pp_tag(v))
    {
    case PP_TAG_NULL:
        pp_put_u8(b, PRESS_W_NULL);
        return 1;
    case PP_TAG_BOOL_FALSE:
        pp_put_u8(b, PRESS_W_FALSE);
        return 1;
    case PP_TAG_BOOL_TRUE:
        pp_put_u8(b, PRESS_W_TRUE);
        return 1;
    case PP_TAG_STR:
    {
        const char *s = (const char *)(uintptr_t)pp_payload(v);
        if (!s)
        {
            pp_put_u8(b, PRESS_W_NULL);
            return 1;
        }
        pp_put_u8(b, PRESS_W_STRING);
        pp_put_string(b, s, strlen(s));
        return 1;
    }
    case PP_TAG_ERROR:
    {
        const char *s = (const char *)(uintptr_t)pp_payload(v);
        pp_put_u8(b, PRESS_W_ERROR);
        pp_put_string(b, s ? s : "error", s ? strlen(s) : 5);
        return 1;
    }
    default:
        b->err = "only numbers, strings, booleans and null can be passed to a plugin";
        return 0;
    }
}

/* ---- Cursor over a received frame -------------------------------------- */

struct pp_cur
{
    const uint8_t *p;
    size_t len;
    size_t pos;
    const char *err; /* NULL while the frame is well formed */
};

static int pp_need(struct pp_cur *c, size_t n)
{
    if (c->err)
        return 0;
    if (c->pos + n > c->len)
        c->err = "truncated frame";
    return !c->err;
}

static int pp_get_u8(struct pp_cur *c, uint8_t *out)
{
    if (!pp_need(c, 1))
        return 0;
    *out = c->p[c->pos++];
    return 1;
}

static int pp_get_u16(struct pp_cur *c, uint32_t *out)
{
    if (!pp_need(c, 2))
        return 0;
    *out = ((uint32_t)c->p[c->pos] << 8) | (uint32_t)c->p[c->pos + 1];
    c->pos += 2;
    return 1;
}

static int pp_get_u32(struct pp_cur *c, uint32_t *out)
{
    if (!pp_need(c, 4))
        return 0;
    *out = ((uint32_t)c->p[c->pos] << 24) | ((uint32_t)c->p[c->pos + 1] << 16) |
           ((uint32_t)c->p[c->pos + 2] << 8) | (uint32_t)c->p[c->pos + 3];
    c->pos += 4;
    return 1;
}

static int pp_get_u64(struct pp_cur *c, uint64_t *out)
{
    if (!pp_need(c, 8))
        return 0;
    uint64_t v = 0;
    for (int i = 0; i < 8; ++i)
        v = (v << 8) | (uint64_t)c->p[c->pos + (size_t)i];
    c->pos += 8;
    *out = v;
    return 1;
}

/* Read a length-prefixed UTF-8 string into a fixed buffer, for tag, version and
 * function names. A name that does not fit is a protocol error. */
static int pp_get_text(struct pp_cur *c, char *out, size_t cap)
{
    uint32_t len = 0;
    if (!pp_get_u32(c, &len) || !pp_need(c, len))
        return 0;
    if ((size_t)len + 1 > cap)
    {
        c->err = "name from plugin is too long";
        return 0;
    }
    if (memchr(c->p + c->pos, '\0', len) != NULL)
    {
        c->err = "name from plugin contains a NUL byte";
        return 0;
    }
    memcpy(out, c->p + c->pos, len);
    out[len] = '\0';
    c->pos += len;
    return 1;
}

/* Decode a wire value. Strings and error messages are copied into malloc'd
 * blocks that live for the process, which is how foreign strings already behave
 * in press (there is no collector: press_release is a no-op). */
static int pp_get_value(struct pp_cur *c, press_val *out)
{
    uint8_t kind = 0;
    if (!pp_get_u8(c, &kind))
        return 0;
    switch (kind)
    {
    case PRESS_W_NULL:
        *out = pp_encode(PP_TAG_NULL, 0);
        return 1;
    case PRESS_W_FALSE:
        *out = pp_encode(PP_TAG_BOOL_FALSE, 0);
        return 1;
    case PRESS_W_TRUE:
        *out = pp_encode(PP_TAG_BOOL_TRUE, 0);
        return 1;
    case PRESS_W_NUMBER:
    {
        uint64_t bits = 0;
        if (!pp_get_u64(c, &bits))
            return 0;
        double d;
        memcpy(&d, &bits, sizeof d);
        /* Real NaNs fold to the canonical pattern so they cannot be mistaken
         * for a tagged value, exactly as value.rs does. */
        *out = (d != d) ? PP_CANONICAL_NAN : (press_val)bits;
        return 1;
    }
    case PRESS_W_STRING:
    case PRESS_W_ERROR:
    {
        uint32_t len = 0;
        if (!pp_get_u32(c, &len) || !pp_need(c, len))
            return 0;
        char *copy = (char *)malloc((size_t)len + 1);
        if (!copy)
        {
            c->err = "out of memory decoding a plugin string";
            return 0;
        }
        memcpy(copy, c->p + c->pos, len);
        copy[len] = '\0';
        c->pos += (size_t)len;
        *out = pp_encode(kind == PRESS_W_ERROR ? PP_TAG_ERROR : PP_TAG_STR,
                         (uint64_t)(uintptr_t)copy);
        return 1;
    }
    default:
        c->err = "unknown value kind from plugin";
        return 0;
    }
}

/* ---- Errors ----------------------------------------------------------- */

static press_val pp_error(const char *message)
{
    size_t n = strlen(message) + 1;
    char *copy = (char *)malloc(n);
    if (!copy)
        return pp_encode(PP_TAG_ERROR, 0);
    memcpy(copy, message, n);
    return pp_encode(PP_TAG_ERROR, (uint64_t)(uintptr_t)copy);
}

/* Errors the host generates carry the tag, as PROTOCOL.md requires. The buffer
 * is sized to the message, so nothing is silently cut off. */
static press_val pp_tagged_error(const char *tag, const char *detail)
{
    const char *safe_tag = tag ? tag : "?";
    size_t need = strlen("plugin : ") + strlen(safe_tag) + strlen(detail) + 1;
    char *message = (char *)malloc(need);
    if (!message)
        return pp_error(detail);
    snprintf(message, need, "plugin %s: %s", safe_tag, detail);
    press_val value = pp_error(message);
    free(message);
    return value;
}

static press_val pp_errorf(const char *tag, const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    char message[1024];
    vsnprintf(message, sizeof message, fmt, ap);
    va_end(ap);
    return pp_tagged_error(tag, message);
}

/* ---- Framing ---------------------------------------------------------- */

static int pp_write_all(int fd, const uint8_t *buf, size_t len)
{
    size_t done = 0;
    while (done < len)
    {
        ssize_t n = send(fd, buf + done, len - done, MSG_NOSIGNAL);
        if (n > 0)
        {
            done += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR)
            continue;
        return 0;
    }
    return 1;
}

static int pp_write_frame(int fd, const uint8_t *payload, size_t len)
{
    uint8_t header[4];
    header[0] = (uint8_t)(len >> 24);
    header[1] = (uint8_t)(len >> 16);
    header[2] = (uint8_t)(len >> 8);
    header[3] = (uint8_t)len;
    if (!pp_write_all(fd, header, 4))
        return 0;
    return pp_write_all(fd, payload, len);
}

/* Read exactly `len` bytes, waiting for readiness while `blocking`. Returns the
 * number of bytes read (short means the plugin closed or failed). */
static size_t pp_read_all(int fd, uint8_t *buf, size_t len, int blocking)
{
    size_t done = 0;
    while (done < len)
    {
        ssize_t n = recv(fd, buf + done, len - done, MSG_WAITALL);
        if (n > 0)
        {
            done += (size_t)n;
            continue;
        }
        if (n == 0)
            break;
        if (errno == EINTR)
            continue;
        if ((errno == EAGAIN || errno == EWOULDBLOCK) && blocking)
        {
            struct pollfd pfd;
            pfd.fd = fd;
            pfd.events = POLLIN;
            pfd.revents = 0;
            if (poll(&pfd, 1, 1000) <= 0)
                break;
            continue;
        }
        break;
    }
    return done;
}

/* Read one frame.
 *
 * Returns 1 on success (*payload malloc'd), 0 when the plugin closed the
 * connection, and -1 when what arrived is not a valid frame. The distinction
 * matters: a closed connection is a crash, a bad frame is a protocol violation,
 * and the caller should tell the user which one happened. */
static int pp_read_frame(int fd, uint8_t **payload, size_t *len)
{
    *payload = NULL;
    *len = 0;
    uint8_t header[4];
    size_t got = pp_read_all(fd, header, 4, 1);
    if (got != 4)
        return got == 0 ? 0 : -1;
    size_t n = ((size_t)header[0] << 24) | ((size_t)header[1] << 16) | ((size_t)header[2] << 8) |
               (size_t)header[3];
    if (n == 0 || n > PRESS_MAX_FRAME)
        return -1;
    uint8_t *buf = (uint8_t *)malloc(n);
    if (!buf)
        return -1;
    if (pp_read_all(fd, buf, n, 1) != n)
    {
        free(buf);
        return 0;
    }
    *payload = buf;
    *len = n;
    return 1;
}

static double pp_now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1e6;
}

/* Idle deadline override, matching rho's PRESS_PLUGIN_TIMEOUT_MS. A function
 * declared "none" keeps no deadline whatever the environment says. */
static uint64_t pp_effective_idle(uint64_t idle_ms)
{
    if (idle_ms == 0)
        return 0;
    const char *env = getenv("PRESS_PLUGIN_TIMEOUT_MS");
    if (env && *env)
    {
        char *end = NULL;
        unsigned long v = strtoul(env, &end, 10);
        if (end != env && v > 0)
            return (uint64_t)v;
    }
    return idle_ms;
}

/* ---- Host callbacks --------------------------------------------------- */

struct pp_callback
{
    const char *name;
    press_val (*fn)(void);
};

static struct pp_callback pp_callbacks[PP_MAX_CALLBACKS];
static uint32_t pp_n_callbacks = 0;

void press_plugin_register_callback(const char *name, press_val (*fn)(void))
{
    if (!name || !fn)
        return;
    for (uint32_t i = 0; i < pp_n_callbacks; ++i)
    {
        if (strcmp(pp_callbacks[i].name, name) == 0)
            return; /* first definition wins, as for a duplicate def */
    }
    if (pp_n_callbacks >= PP_MAX_CALLBACKS)
        return;
    pp_callbacks[pp_n_callbacks].name = name;
    pp_callbacks[pp_n_callbacks].fn = fn;
    pp_n_callbacks++;
}

/* v1 callbacks take no arguments, matching pressUI's zero-argument view rule. */
static press_val pp_run_callback(const char *name)
{
    for (uint32_t i = 0; i < pp_n_callbacks; ++i)
    {
        if (strcmp(pp_callbacks[i].name, name) == 0)
            return pp_callbacks[i].fn();
    }
    char message[512];
    snprintf(message, sizeof message,
             "no callable Press function `%s`: a plugin callback must be a zero-argument def",
             name);
    return pp_error(message);
}

/* ---- Plugin processes ------------------------------------------------- */

struct pp_plugin
{
    const struct press_plugin_desc *desc;
    int fd;
    pid_t pid;
    int live; /* process running and HELLO accepted */
    /* Results that arrived while we were waiting for a different call. */
    uint64_t pending_ids[PP_MAX_PENDING];
    press_val pending_values[PP_MAX_PENDING];
    uint32_t n_pending;
};

static struct pp_plugin pp_plugin_slots[PP_MAX_PLUGINS];
static uint32_t pp_n_slots = 0;
static int pp_atexit_installed = 0;
static uint64_t pp_next_call_id = 1;

static struct pp_plugin *pp_lookup_or_open(const struct press_plugin_desc *desc)
{
    for (uint32_t i = 0; i < pp_n_slots; ++i)
    {
        if (pp_plugin_slots[i].desc == desc)
            return &pp_plugin_slots[i];
    }
    if (pp_n_slots >= PP_MAX_PLUGINS)
        return NULL;
    struct pp_plugin *pp = &pp_plugin_slots[pp_n_slots++];
    pp->desc = desc;
    pp->fd = -1;
    pp->pid = -1;
    pp->live = 0;
    pp->n_pending = 0;
    return pp;
}

/* Close the connection, ask for shutdown, and make sure no zombie is left. The
 * slot stays usable: the next call starts a fresh process. */
static void pp_stop(struct pp_plugin *pp)
{
    if (pp->fd >= 0)
    {
        uint8_t frame[1] = {PRESS_M_SHUTDOWN};
        (void)pp_write_frame(pp->fd, frame, sizeof frame);
        close(pp->fd);
        pp->fd = -1;
    }
    if (pp->pid > 0)
    {
        double deadline = pp_now_ms() + PP_SHUTDOWN_MS;
        int status = 0;
        int reaped = 0;
        for (;;)
        {
            pid_t r = waitpid(pp->pid, &status, WNOHANG);
            if (r == pp->pid || r < 0)
            {
                reaped = 1;
                break;
            }
            if (pp_now_ms() >= deadline)
                break;
            usleep(2000);
        }
        if (!reaped)
        {
            kill(pp->pid, SIGKILL);
            waitpid(pp->pid, &status, 0);
        }
        pp->pid = -1;
    }
    pp->live = 0;
    pp->n_pending = 0;
}

void press_plugin_shutdown_all(void)
{
    for (uint32_t i = 0; i < pp_n_slots; ++i)
    {
        if (pp_plugin_slots[i].fd >= 0 || pp_plugin_slots[i].pid > 0)
            pp_stop(&pp_plugin_slots[i]);
    }
}

/* Start the plugin process and complete the HELLO exchange. Returns 0 when the
 * plugin is ready, otherwise a Press error value. */
static press_val pp_start(struct pp_plugin *pp)
{
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0)
        return pp_tagged_error(pp->desc->tag, "socketpair failed");
    fflush(stdout);
    fflush(stderr);
    pid_t pid = fork();
    if (pid < 0)
    {
        close(sv[0]);
        close(sv[1]);
        return pp_tagged_error(pp->desc->tag, "fork failed");
    }
    if (pid == 0)
    {
        /* Child: the socket becomes stdin and stdout. dup2 clears the
         * close-on-exec flag on the new descriptors, so the socket survives
         * exec. stderr stays inherited so plugin logs reach the terminal. */
        int fd = sv[1];
        if (dup2(fd, 0) < 0)
            _exit(127);
        if (dup2(fd, 1) < 0)
            _exit(127);
        if (fd > 1)
            close(fd);
        close(sv[0]);
        execl(pp->desc->exe, pp->desc->tag, (char *)NULL);
        fprintf(stderr, "plugin %s: cannot start %s: %s\n", pp->desc->tag, pp->desc->exe,
                strerror(errno));
        _exit(127);
    }
    close(sv[1]);
    pp->fd = sv[0];
    pp->pid = pid;
    pp->live = 0;
    pp->n_pending = 0;

    /* HELLO: u8 type, u16 protocol version. */
    uint8_t hello[3] = {PRESS_M_HELLO, (uint8_t)(PROTOCOL_VERSION_WIRE >> 8),
                        (uint8_t)PROTOCOL_VERSION_WIRE};
    if (!pp_write_frame(pp->fd, hello, sizeof hello))
    {
        pp_stop(pp);
        return pp_tagged_error(pp->desc->tag, "could not greet the plugin process");
    }

    struct pollfd pfd;
    pfd.fd = pp->fd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    int ready = poll(&pfd, 1, PP_HELLO_MS);
    if (ready == 0)
    {
        pp_stop(pp);
        return pp_errorf(pp->desc->tag, "did not answer HELLO within %d ms", PP_HELLO_MS);
    }
    uint8_t *payload = NULL;
    size_t len = 0;
    int hello_frame = pp_read_frame(pp->fd, &payload, &len);
    if (hello_frame == 0)
    {
        pp_stop(pp);
        return pp_tagged_error(pp->desc->tag, "the plugin process closed the connection");
    }
    if (hello_frame < 0)
    {
        pp_stop(pp);
        return pp_tagged_error(pp->desc->tag, "sent a frame the protocol cannot parse");
    }
    struct pp_cur cur = {payload, len, 0, NULL};
    uint8_t kind = 0;
    uint32_t protocol = 0;
    char tag[128];
    char version[128];
    tag[0] = '\0';
    version[0] = '\0';
    int ok = 0;
    press_val result = 0;
    if (!pp_get_u8(&cur, &kind) || kind != PRESS_M_HELLO_REPLY)
    {
        result = pp_tagged_error(pp->desc->tag, "unexpected first message from the plugin");
    }
    else if (!pp_get_u16(&cur, &protocol) || !pp_get_text(&cur, tag, sizeof tag) ||
             !pp_get_text(&cur, version, sizeof version))
    {
        result = pp_tagged_error(pp->desc->tag,
                                 cur.err ? cur.err : "malformed HELLO_REPLY");
    }
    else if (protocol != PROTOCOL_VERSION_WIRE)
    {
        result = pp_errorf(pp->desc->tag, "speaks protocol %u, this host speaks %u", protocol,
                           (unsigned)PROTOCOL_VERSION_WIRE);
    }
    else if (strcasecmp(tag, pp->desc->tag) != 0)
    {
        result = pp_errorf(pp->desc->tag, "reported the tag `%s`", tag);
    }
    else if (pp->desc->version && strcmp(version, pp->desc->version) != 0)
    {
        result = pp_errorf(pp->desc->tag, "reported version `%s`, the project pinned `%s`",
                           version, pp->desc->version);
    }
    else
    {
        ok = 1;
    }
    free(payload);
    if (!ok)
    {
        pp_stop(pp);
        return result ? result : pp_tagged_error(pp->desc->tag, "rejected the plugin handshake");
    }
    pp->live = 1;
    return 0;
}

/* Wait for the result of `want`, servicing any plugin callback that arrives
 * first. Results for other calls are cached so that a nested call - a view that
 * calls back into the same plugin - cannot steal the outer call's answer. */
static press_val pp_wait(struct pp_plugin *pp, uint64_t want, uint64_t idle_ms)
{
    idle_ms = pp_effective_idle(idle_ms);
    double deadline = idle_ms ? pp_now_ms() + (double)idle_ms : 0.0;
    for (;;)
    {
        for (uint32_t i = 0; i < pp->n_pending; ++i)
        {
            if (pp->pending_ids[i] == want)
            {
                press_val v = pp->pending_values[i];
                press_val last_v = pp->pending_values[pp->n_pending];
                uint64_t last_i = pp->pending_ids[pp->n_pending];
                pp->n_pending--;
                pp->pending_ids[i] = last_i;
                pp->pending_values[i] = last_v;
                return v;
            }
        }
        int timeout = 1000;
        if (idle_ms)
        {
            double left = deadline - pp_now_ms();
            if (left <= 0)
            {
                pp_stop(pp);
                return pp_errorf(pp->desc->tag,
                                 "did not answer within %llu ms; the process was stopped",
                                 (unsigned long long)idle_ms);
            }
            timeout = left > 2000.0 ? 2000 : (int)left;
        }
        struct pollfd pfd;
        pfd.fd = pp->fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int ready = poll(&pfd, 1, timeout);
        if (ready < 0)
        {
            if (errno == EINTR)
                continue;
            pp_stop(pp);
            return pp_tagged_error(pp->desc->tag, "the plugin connection failed");
        }
        if (ready == 0)
        {
            if (!idle_ms)
                continue; /* no deadline: keep waiting for the event loop */
            pp_stop(pp);
            return pp_errorf(pp->desc->tag,
                             "stopped responding within %llu ms; the process was stopped",
                             (unsigned long long)idle_ms);
        }
        uint8_t *payload = NULL;
        size_t len = 0;
        int frame = pp_read_frame(pp->fd, &payload, &len);
        if (frame == 0)
        {
            pp_stop(pp);
            return pp_tagged_error(pp->desc->tag,
                                   "the plugin process exited; the next call starts a new one");
        }
        if (frame < 0)
        {
            pp_stop(pp);
            return pp_tagged_error(pp->desc->tag,
                                   "sent a frame the protocol cannot parse; the process was "
                                   "stopped and the next call starts a new one");
        }
        if (idle_ms)
            deadline = pp_now_ms() + (double)idle_ms; /* any frame resets the deadline */

        struct pp_cur cur = {payload, len, 0, NULL};
        uint8_t kind = 0;
        uint64_t id = 0;
        press_val value = 0;
        const char *failure = NULL;
        int have_result = 0;
        if (!pp_get_u8(&cur, &kind))
            failure = "malformed frame from plugin";
        else if (kind == PRESS_M_RESULT)
        {
            if (!pp_get_u64(&cur, &id) || !pp_get_value(&cur, &value))
                failure = cur.err ? cur.err : "malformed result frame";
            else
                have_result = 1;
        }
        else if (kind == PRESS_M_CALLBACK)
        {
            char name[256];
            name[0] = '\0';
            if (!pp_get_u64(&cur, &id) || !pp_get_text(&cur, name, sizeof name))
                failure = cur.err ? cur.err : "malformed callback frame";
            else
            {
                /* The callback may return something that cannot cross the
                 * protocol (an array, say). Report that to the plugin as an
                 * error value instead of tearing down the session. */
                press_val cb = pp_run_callback(name);
                struct pp_buf reply;
                memset(&reply, 0, sizeof reply);
                pp_put_u8(&reply, PRESS_M_CALLBACK_RESULT);
                pp_put_u64(&reply, id);
                if (!pp_put_value(&reply, cb))
                {
                    const char *why = reply.err;
                    free(reply.data);
                    memset(&reply, 0, sizeof reply);
                    pp_put_u8(&reply, PRESS_M_CALLBACK_RESULT);
                    pp_put_u64(&reply, id);
                    pp_put_value(&reply, pp_errorf(pp->desc->tag,
                                                   "Press callback `%s` returned a value that "
                                                   "cannot cross the protocol (%s)",
                                                   name, why ? why : "unsupported"));
                    if (reply.err)
                        failure = "callback result could not be encoded";
                }
                if (!failure && !pp_write_frame(pp->fd, reply.data, reply.len))
                    failure = "could not answer the plugin callback";
                free(reply.data);
            }
        }
        else if (kind == PRESS_M_HELLO_REPLY)
        {
            /* Nothing expects a second HELLO_REPLY; ignore it rather than
             * treating a chatty plugin as fatal. */
        }
        else
        {
            failure = "unexpected message type from plugin";
        }
        free(payload);
        if (failure)
        {
            pp_stop(pp);
            return pp_tagged_error(pp->desc->tag, failure);
        }
        if (have_result)
        {
            if (id == want)
                return value;
            if (pp->n_pending < PP_MAX_PENDING)
            {
                pp->pending_ids[pp->n_pending] = id;
                pp->pending_values[pp->n_pending] = value;
                pp->n_pending++;
            }
            /* Overflow is dropped: the plugin's own deadline will surface it. */
        }
    }
}

press_val press_plugin_call(const char *tag, const char *fn, const press_val *args,
                            press_u32 argc)
{
    if (!tag || !fn)
        return pp_error("a plugin call is missing its tag or function name");
    if (!pp_atexit_installed)
    {
        /* Plugins must not outlive the program that started them. */
        atexit(press_plugin_shutdown_all);
        pp_atexit_installed = 1;
    }
    const struct press_plugin_desc *desc = NULL;
    for (uint32_t i = 0; i < press_plugin_count; ++i)
    {
        if (strcasecmp(press_plugins[i].tag, tag) == 0)
        {
            desc = &press_plugins[i];
            break;
        }
    }
    if (!desc)
        return pp_errorf(NULL, "no plugin is built into this program for tag `%s`", tag);

    const struct press_plugin_fn *spec = NULL;
    for (uint32_t i = 0; i < desc->n_fns; ++i)
    {
        if (strcmp(desc->fns[i].name, fn) == 0)
        {
            spec = &desc->fns[i];
            break;
        }
    }
    if (!spec)
    {
        char message[1024];
        size_t used = (size_t)snprintf(message, sizeof message, "has no function `%s` (declared: ",
                                       fn);
        if (used >= sizeof message)
            used = sizeof message - 1;
        for (uint32_t i = 0; i < desc->n_fns && used + 2 < sizeof message; ++i)
        {
            int wrote = snprintf(message + used, sizeof message - used, "%s%s", i ? ", " : "",
                                 desc->fns[i].name);
            if (wrote < 0 || (size_t)wrote >= sizeof message - used)
                break;
            used += (size_t)wrote;
        }
        if (used + 1 < sizeof message)
            snprintf(message + used, sizeof message - used, ")");
        return pp_tagged_error(desc->tag, message);
    }

    struct pp_plugin *pp = pp_lookup_or_open(desc);
    if (!pp)
        return pp_tagged_error(desc->tag, "too many plugins in one program");
    if (!pp->live)
    {
        press_val failure = pp_start(pp);
        if (failure != 0)
            return failure;
    }

    struct pp_buf frame;
    memset(&frame, 0, sizeof frame);
    uint64_t id = pp_next_call_id++;
    pp_put_u8(&frame, PRESS_M_CALL);
    pp_put_u64(&frame, id);
    pp_put_string(&frame, fn, strlen(fn));
    pp_put_u32(&frame, argc);
    for (press_u32 i = 0; i < argc; ++i)
    {
        if (!pp_put_value(&frame, args[i]))
            break;
    }
    if (frame.err)
    {
        free(frame.data);
        return pp_tagged_error(desc->tag, frame.err);
    }
    if (!pp_write_frame(pp->fd, frame.data, frame.len))
    {
        free(frame.data);
        pp_stop(pp);
        return pp_tagged_error(desc->tag, "could not send the call to the plugin process");
    }
    free(frame.data);
    return pp_wait(pp, id, spec->idle_ms);
}
