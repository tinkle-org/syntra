#ifndef SYNTRA_GO_H
#define SYNTRA_GO_H
#include "syntra_managed.h"
#ifdef __cplusplus
extern "C" {
#endif

/* go-tcp adds this owner to the managed client ABI. No foreign callbacks.
 * All views are borrowed, immutable and counted (not NUL-terminated).
 * Non-NULL pointers must be valid, aligned and live throughout the call;
 * required outputs are independently writable and may not overlap inputs,
 * the owner, or other outputs. NULL input data is valid only at zero length.
 * Do not cast between owner types. Invalid memory, allocator aborts and
 * panic=abort are not recoverable ABI errors. */
typedef struct syntra_listener_t syntra_listener_t;
typedef struct syntra_listener_config_t {
    syntra_view_t address, scope, private_key, credential, handle, authorization_key;
    uint32_t server_key_id;
    uint64_t epoch;
    syntra_view_t methods;
} syntra_listener_config_t;

/* Synchronous local bind on a non-Tokio thread; OK returns the actual port,
 * not peer readiness. Numeric IP:port <=64 bytes (bracket IPv6), no wildcard
 * or multicast address; port 0 requests an ephemeral port. Configuration is
 * copied, not retained by reference. Scope: exact UTF-8, 1..255 bytes. One
 * returning TCP enrollment: nonzero 32-byte private key, nonzero 8-byte handle,
 * nonzero 32-byte authorization key, nonzero epoch, exact u32 server key ID.
 * Supply an independently provisioned pin to clients. Verified context + exact
 * 1..8192 byte encrypted hello credential binds the sole local principal.
 * Methods: 1..64 distinct Core paths, <=512 bytes each, <=16384 bytes total,
 * separated by single LF bytes. No trailing LF, blank lines, whitespace or
 * normalization; comparison is literal and case-sensitive, never a pattern.
 * No persistence/rotation: close to retire this provisioning, open to replace.
 * ABI mismatch: ABI_MISMATCH. Invalid config, required NULL pointer or Tokio
 * context: INVALID. Local bind registration waits at most 5s after submission.
 * Bind/registration failure: INTERNAL. On failure with valid outputs: NULL,0. */
int32_t syntra_listener_open(uint32_t abi, const syntra_listener_config_t *,
    syntra_listener_t **out, uint16_t *bound_port);

/* Poll, never wait for a request. Up to 32 admitted connections and 32 foreign
 * dispatches (queued + taken) per listener. The protected frame limit is 1 MiB.
 * OK transfers method and payload: free each once with syntra_free(data,len),
 * including empty (NULL,0). PENDING means no dispatch; CLOSED after close starts;
 * INTERNAL reports a failed queue or unexpected supervisor exit.
 * A nonzero token is unique, not a wire request ID. Take, cancelled and complete
 * may be concurrent on a live owner. Cancellation (0/1) is advisory; the caller
 * must fence its effects and complete every taken token once work really stops,
 * even after disconnect, timeout or close. No cancellation poll releases a lease. */
int32_t syntra_listener_take(syntra_listener_t *, uint64_t *token,
    syntra_bytes_t *method, syntra_bytes_t *payload);
int32_t syntra_listener_cancelled(syntra_listener_t *, uint64_t token, uint32_t *cancelled);
/* code 0: opaque success result <=1048448 bytes; Core error 1..16: empty result.
 * INVALID leaves the token live. OK accepts a candidate, not proof of delivery.
 * STALE means unknown/already consumed, or acknowledges late work and releases
 * its lease without delivering a result. After close begins a valid completion
 * of taken work releases the lease and returns STALE. Never retry a mutation. */
int32_t syntra_listener_complete(syntra_listener_t *, uint64_t token,
    int32_t code, syntra_view_t result);

/* EXCLUSIVE on every attempt: no overlapping calls, including other closes.
 * Fences admission and take, retires undelivered work, signals managed shutdown.
 * SHUTDOWN_INCOMPLETE: retain owner; query/complete taken tokens between close
 * attempts and retry. Does not wait for work, advance deadlines or free on any
 * non-OK. A drained supervisor/queue failure is reported once as INTERNAL; retry to
 * release. Only OK consumes the pointer: cease ALL use (including retries). */
int32_t syntra_listener_close(syntra_listener_t *);

/* SDK owners are non-reused integer IDs, never foreign pointers. All operations
 * accept concurrent calls. Successful close is idempotent. wait/call/close may
 * block the calling thread; probe is borrowed only until return and returns
 * 0 to keep waiting, -20 for cancellation or -21 for an expired deadline.
 * Both close functions start cleanup for a live owner before checking the probe.
 * When reaching the wait path, a NULL probe returns INVALID without joining;
 * retry with a non-NULL probe to observe cleanup. Client close from within an
 * SDK client probe, or server close from its own dispatch thread, returns
 * SHUTDOWN_INCOMPLETE without checking the probe. Join from outside the callback.
 * Close on a retired ID returns OK without checking the probe; server close
 * reports an already-recorded terminal failure once without checking it either.
 * All callbacks must return promptly and must not unwind across the ABI. */
#define SYNTRA_SDK_CANCELLED (-20)
#define SYNTRA_SDK_DEADLINE (-21)
#define SYNTRA_SDK_NOT_READY (-22)
typedef int32_t (*syntra_sdk_probe_fn)(uintptr_t);
int32_t syntra_sdk_open(const syntra_managed_config_t *config, uint64_t *id);
int32_t syntra_sdk_status(uint64_t id, syntra_lane_status_t *status);
int32_t syntra_sdk_ready(uint64_t id, uintptr_t ctx, syntra_sdk_probe_fn probe, syntra_lane_status_t *status);
int32_t syntra_sdk_call(uint64_t id, syntra_view_t method, syntra_view_t payload, uint32_t timeout_ms, uintptr_t ctx, syntra_sdk_probe_fn probe, int32_t *rpc_code, syntra_bytes_t *result);
int32_t syntra_sdk_client_close(uint64_t id, uintptr_t ctx, syntra_sdk_probe_fn probe);

/* Rust delivers up to 16 requests concurrently. start must copy both views,
 * schedule the foreign handler and return its cancellation cookie promptly. A
 * zero cookie rejects dispatch (no work started). For each nonzero cookie Rust
 * invokes finish_cookie once, on cancellation or completion, to signal the
 * handler context and release the cookie. The handler must acknowledge once it
 * actually stops, even on cancellation. drop_owner runs once after all foreign
 * work stops; listen failure never takes ownership of the callback context.
 * Wait for close outside application handlers (a handler cannot join itself).
 * A successful joined close guarantees no further use of the callbacks. */
typedef uintptr_t (*syntra_sdk_start_fn)(uintptr_t, uint64_t, uint64_t, syntra_view_t, syntra_view_t);
typedef void (*syntra_sdk_drop_fn)(uintptr_t);
int32_t syntra_sdk_listen(const syntra_listener_config_t *config, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, uint64_t *id, uint16_t *port);
/* Same result rules as syntra_listener_complete, except a completion candidate
 * that would return INVALID is replaced with a Core INTERNAL reply. For a taken
 * token this still acknowledges stopped work and releases its lease: OK means
 * completion was accepted, not delivered; STALE means unknown/already
 * consumed, or a late acknowledgment with no result delivered. */
int32_t syntra_sdk_complete(uint64_t id, uint64_t token, int32_t rpc_code, syntra_view_t result);
int32_t syntra_sdk_server_close(uint64_t id, uintptr_t ctx, syntra_sdk_probe_fn probe);
#ifdef __cplusplus
}
#endif
#endif
