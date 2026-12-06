/* Press plugin host runtime, protocol version 1.
 *
 * A Press program never links a plugin. Instead it links this runtime, which
 * keeps one persistent child process per plugin tag and speaks the framed
 * protocol in `press-rs-lib/PROTOCOL.md` over a socketpair: the child's stdin
 * and stdout are the two ends of the socket, stderr stays inherited so plugin
 * logs reach the terminal.
 *
 * `rho build` compiles this file together with a generated config file that
 * declares `press_plugins` / `press_plugin_count`. Everything the runtime needs
 * is recorded there at build time: tag, executable path, exported functions and
 * their idle timeouts. Nothing is searched for at run time, so a program keeps
 * using exactly the plugin build the project pinned.
 *
 * The ABI mirrors `press/src/value.rs`: a press_val is a u64, an inline f64 or a
 * quiet-NaN pattern with a 4-bit tag stored offset by 8.
 */
#ifndef PRESS_PLUGIN_HOST_H
#define PRESS_PLUGIN_HOST_H

#include <stddef.h>
#include <stdint.h>

typedef uint64_t press_val;
typedef uint32_t press_u32;

/* Value kinds on the wire. */
#define PRESS_W_NULL 0
#define PRESS_W_FALSE 1
#define PRESS_W_TRUE 2
#define PRESS_W_NUMBER 3
#define PRESS_W_STRING 4
#define PRESS_W_ERROR 5

/* Message types, host -> plugin. */
#define PRESS_M_HELLO 1
#define PRESS_M_CALL 2
#define PRESS_M_CALLBACK_RESULT 3
#define PRESS_M_SHUTDOWN 4
/* Message types, plugin -> host. */
#define PRESS_M_HELLO_REPLY 10
#define PRESS_M_RESULT 11
#define PRESS_M_CALLBACK 12

#define PRESS_MAX_FRAME (64u * 1024u * 1024u)

/* Protocol version this runtime speaks, used in HELLO. */
#define PROTOCOL_VERSION_WIRE 1u

/* One exported function, as declared by the plugin manifest. */
struct press_plugin_fn {
    const char *name;
    /* Idle deadline in ms. 0 means "none": no deadline at all. */
    uint64_t idle_ms;
};

/* One plugin this program may call. */
struct press_plugin_desc {
    const char *tag;
    /* Version the project pinned; the plugin must report exactly this. */
    const char *version;
    const char *exe;
    const struct press_plugin_fn *fns;
    uint32_t n_fns;
};

extern const struct press_plugin_desc press_plugins[];
extern const uint32_t press_plugin_count;

/* Host-side entry points used by generated code. */
press_val press_plugin_call(const char *tag, const char *fn, const press_val *args,
                            press_u32 argc);
/* Register a zero-argument Press function as a plugin callback target. */
void press_plugin_register_callback(const char *name, press_val (*fn)(void));
/* Politely stop every running plugin. Installed with atexit(). */
void press_plugin_shutdown_all(void);

#endif /* PRESS_PLUGIN_HOST_H */
