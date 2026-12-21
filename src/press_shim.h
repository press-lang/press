/* Stable press foreign ABI, mirrored by src/abi.rs.
 *
 * v1 FREEZE (plan §3.0): this header together with src/abi.rs and
 * src/value.rs is the frozen v1 contract. Any change (structured errors,
 * press_alloc exposure, new tags) requires a versioned v2 proposal with
 * conformance tests (plan D1). Do not extend without bumping the version.
 *
 * A shim exports exactly one C symbol: `press_shim_<lang>(void)`, returning a
 * pointer to a process-lifetime descriptor built from these structs. Everything
 * else is compiled with -fvisibility=hidden and localized with objcopy, so two
 * shims may define the same helper names without colliding.
 */
#ifndef PRESS_SHIM_H
#define PRESS_SHIM_H

#include <stdint.h>
#include <string.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef uint64_t press_val;
typedef uint32_t press_status;

#define PRESS_STATUS_OK    ((press_status)0)
#define PRESS_STATUS_ERR   ((press_status)1)
#define PRESS_STATUS_THROW ((press_status)2)

/* NaN-boxing constants: keep in sync with src/value.rs. */
#define PRESS_NAN_MASK     UINT64_C(0x7ff8000000000000)
#define PRESS_TAG_MASK     UINT64_C(0x000f000000000000)
#define PRESS_PAYLOAD_MASK UINT64_C(0x0000ffffffffffff)

#define PRESS_TAG_NULL       UINT64_C(1)
#define PRESS_TAG_BOOL_FALSE UINT64_C(2)
#define PRESS_TAG_BOOL_TRUE  UINT64_C(3)
#define PRESS_TAG_STR        UINT64_C(4)
#define PRESS_TAG_ARRAY      UINT64_C(5)
#define PRESS_TAG_FOREIGN    UINT64_C(6)
#define PRESS_TAG_CELL       UINT64_C(7)
#define PRESS_TAG_OBJECT     UINT64_C(6)
/* Tags are stored offset by 8; logical tag 0 uses raw tag bits 8. */
#define PRESS_TAG_ERROR      UINT64_C(0)

static inline int press_is_number(press_val v) {
  return (v & PRESS_NAN_MASK) != PRESS_NAN_MASK;
}

static inline press_val press_number(double d) {
  press_val bits;
  memcpy(&bits, &d, sizeof(bits));
  if ((bits & PRESS_NAN_MASK) == PRESS_NAN_MASK) return PRESS_NAN_MASK;
  return bits;
}

static inline double press_as_number(press_val v) {
  double d;
  memcpy(&d, &v, sizeof(d));
  return d;
}

static inline uint64_t press_tag(press_val v) {
  return (((v & PRESS_TAG_MASK) >> 48) - 8) & 0xf;
}

static inline uint64_t press_payload(press_val v) {
  return v & PRESS_PAYLOAD_MASK;
}

static inline press_val press_tagged(uint64_t tag, uint64_t payload) {
  return PRESS_NAN_MASK | (((tag + 8) & 0xf) << 48) | (payload & PRESS_PAYLOAD_MASK);
}

/* press string values own NUL-terminated bytes for the process lifetime. */
static inline press_val press_string(const char *s) {
  return press_tagged(PRESS_TAG_STR, (uint64_t)(uintptr_t)s);
}

static inline const char *press_string_ptr(press_val v) {
  return (const char *)(uintptr_t)press_payload(v);
}

static inline press_val press_error(const char *message) {
  return press_tagged(PRESS_TAG_ERROR, (uint64_t)(uintptr_t)message);
}

/* `(void*)` on entry, `const press_val*` on call. No receiver: press has no
 * object model outside arrays, and all shim state lives inside the shim. */
typedef press_status (*press_fn)(const press_val *args, uint32_t argc,
                                 press_val *out);

typedef struct {
  const char *name;
  press_fn fn;
} press_fn_entry;

typedef struct {
  const char *language;
  uint32_t nfns;
  const press_fn_entry *fns;
  press_status (*init)(void);
  void (*fini)(void);
} press_shim;

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* PRESS_SHIM_H */
