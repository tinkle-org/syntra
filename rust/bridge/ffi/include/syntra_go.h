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

/* go-tcp: explicit ordered routes and a separately provisioned allowlist (each
 * 1..256 entries). The endpoint kind, numeric dial address, and (for a proxy)
 * target IP literal or ASCII DNS name and port must match an allowlist entry.
 * A direct entry has an empty target and zero target port. A proxy can use
 * no credentials (two empty views) or two nonempty views of up to 255 bytes.
 * CONNECT Basic requires printable ASCII and no colon in the username. Proxy
 * credentials are cleartext on the proxy hop; use a trusted proxy/network.
 * config.address must be empty; the other fields explicitly select Bootstrap
 * or Returning and provision the same trusted Syntra identity on all paths.
 * The config, policy, arrays and views are borrowed only through the open
 * call. A valid id output is zero on rejection. No implicit or cross-carrier
 * fallback. Wait for readiness before sending work. */
#define SYNTRA_GO_TCP_DIRECT 1u
#define SYNTRA_GO_TCP_SOCKS5 2u
#define SYNTRA_GO_TCP_HTTP_CONNECT 3u
typedef struct syntra_tcp_endpoint_t {
    uint32_t kind;
    syntra_view_t address, target_host;
    uint16_t target_port;
} syntra_tcp_endpoint_t;
typedef struct syntra_tcp_route_t {
    syntra_tcp_endpoint_t endpoint;
    syntra_view_t proxy_username, proxy_password;
} syntra_tcp_route_t;
typedef struct syntra_tcp_route_policy_t {
    const syntra_tcp_route_t *routes;
    uintptr_t route_count;
    const syntra_tcp_endpoint_t *allowlist;
    uintptr_t allowlist_count;
} syntra_tcp_route_policy_t;
int32_t syntra_sdk_open_tcp_routes(const syntra_managed_config_t *config, const syntra_tcp_route_policy_t *policy, uint64_t *id);
/* Explicit empty ClientHello on pinned TCP only. config.credential must have
 * length zero; config.mode selects Bootstrap or Returning with its normal
 * trust inputs. NULL policy selects config.address; otherwise the route
 * contract above applies. The listener must independently authorize the hello. */
int32_t syntra_sdk_open_tcp_empty_hello(const syntra_managed_config_t *config, const syntra_tcp_route_policy_t *policy, uint64_t *id);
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

/* Additive go-wss exports. Same Returning enrollment, callback ownership and
 * numeric-address rules as open/listen. The client still requires its Syntra
 * server_pin. server_name is an ASCII DNS name (not an IP, URL or wildcard),
 * verified against the certificate by the client and required as SNI by the
 * listener. roots and chain are arrays of 1..16 DER certificate views, each
 * 1..65536 bytes. The server chain is leaf first; tls_private_key is PKCS#8
 * DER (up to 65536 bytes), separate from the Syntra X25519 private key.
 * Inputs are copied during the call. TLS 1.3 and http/1.1 ALPN are required;
 * no system roots, resumption, 0-RTT, plaintext or carrier fallback. Client
 * admission is interactive-only; no bootstrap, recovery or bulk over WSS. */
int32_t syntra_sdk_open_wss(const syntra_managed_config_t *config, syntra_view_t server_name, const syntra_view_t *roots, uintptr_t root_count, uint64_t *id);
int32_t syntra_sdk_listen_wss(const syntra_listener_config_t *config, syntra_view_t server_name, const syntra_view_t *chain, uintptr_t chain_count, syntra_view_t tls_private_key, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, uint64_t *id, uint16_t *port);

/* Development-only plain WS; the numeric address must be loopback. Still uses
 * the independent Noise pin and exact Returning enrollment. No carrier fallback.
 * Same config, output and callback ownership as open/listen. Requires go-wss. */
int32_t syntra_sdk_open_ws(const syntra_managed_config_t *config, uint64_t *id);
int32_t syntra_sdk_listen_ws(const syntra_listener_config_t *config, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, uint64_t *id, uint16_t *port);
/* Same result rules as syntra_listener_complete, except a completion candidate
 * that would return INVALID is replaced with a Core INTERNAL reply. For a taken
 * token this still acknowledges stopped work and releases its lease: OK means
 * completion was accepted, not delivered; STALE means unknown/already
 * consumed, or a late acknowledgment with no result delivered. */
int32_t syntra_sdk_complete(uint64_t id, uint64_t token, int32_t rpc_code, syntra_view_t result);
/* Failure-only completion with the same acknowledgment rules. Supply a registered
 * nonzero code and recipient-safe text, never private diagnostics. Text must be
 * valid UTF-8, at most 4096 bytes and free of control characters (including NUL).
 * The view is borrowed for this call only. Absent or invalid text uses the same
 * generic message as syntra_sdk_complete without changing a valid code. */
int32_t syntra_sdk_complete_status(uint64_t id, uint64_t token, int32_t rpc_code, syntra_view_t public_text);
/* Observe accept-loop exit only: OK on normal stop, INTERNAL on listener
 * failure, CLOSED for an unknown ID or after joined close. Cancellation or
 * deadline ends only this wait. ctx/probe are borrowed for this call; no host
 * work is joined and the close result is not consumed. */
int32_t syntra_sdk_server_wait(uint64_t id, uintptr_t ctx, syntra_sdk_probe_fn probe);
int32_t syntra_sdk_server_close(uint64_t id, uintptr_t ctx, syntra_sdk_probe_fn probe);

/* Opt-in protected TCP gateway. Same view, callback, dispatch, bind and join
 * contracts as listen. The two nonempty method tables use the listener method
 * format and must be disjoint. Bootstrap authenticates ONLY the independently
 * pinned server and checks the explicit encrypted hello bearer (32..8192 bytes).
 * It grants access to the bootstrap table, never an enrolled identity. The
 * application must independently authorize enrollment before invoking add_peer;
 * neither a routing handle nor reaching a bootstrap handler grants that right. */
typedef struct syntra_gateway_config_t {
    syntra_view_t address, scope, private_key, bootstrap_credential, bootstrap_methods, returning_methods;
    uint32_t server_key_id;
} syntra_gateway_config_t;
int32_t syntra_sdk_gateway(const syntra_gateway_config_t *config, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, uint64_t *id, uint16_t *port);
/* Explicit Bootstrap only: mode 1, empty handle and authorization_key, epoch 0;
 * nonzero provisioned server_pin, exact scope and server_key_id. Existing open
 * remains Returning only. No failed proof/pin ever triggers a mode switch. */
int32_t syntra_sdk_open_bootstrap(const syntra_managed_config_t *config, uint64_t *id);
/* Local trusted application operations, not wire RPCs. Register <=32 distinct
 * peers over this listener's lifetime, exact scope/key ID, fresh random nonzero
 * handle and AK, nonzero epoch, nonempty encrypted hello credential. Never
 * replace or revive a handle. In-memory only: no durable authority or restore.
 * Revoke fences new admission and dispatch, signals pending foreign work and
 * makes live bindings fail the transport validity check. OK is NOT a joined
 * disconnect, rollback of admitted effects or retraction of bytes already sent.
 * Only joined server close proves all callbacks stopped. */
int32_t syntra_sdk_add_peer(uint64_t id, syntra_view_t scope, uint32_t server_key_id, syntra_view_t handle, uint64_t epoch, syntra_view_t authorization_key, syntra_view_t credential);
int32_t syntra_sdk_revoke_peer(uint64_t id, syntra_view_t handle);
/* Local enqueue only; requires exactly one eligible live binding. No offline
 * queue, fan-out, delivery receipt or replay across reconnect. */
int32_t syntra_sdk_notify_peer(uint64_t id, syntra_view_t handle, syntra_view_t payload);
/* For a live taken gateway token only. Big-endian handle decoded as an integer;
 * zero means bootstrap. Never populated from the request's payload. */
int32_t syntra_sdk_dispatch_peer(uint64_t id, uint64_t token, uint64_t *peer);
/* Provider-backed gateway. Mode tables have at most 256 total entries, each
 * <=512 bytes, exact Core method grammar. An empty table disables that mode.
 * Empty hello is rejected by default per mode; opting in still runs authorize.
 * The same start callback receives policy stages "lookup" (no payload) and
 * "authorize" (verified encrypted hello credential), disjoint from RPC paths.
 * The counted views are borrowed during start; returning 0 rejects the job.
 * A nonzero cookie transfers cancellation ownership, not stop acknowledgment.
 * The embedder must do current per-call policy before any RPC handler effects. */
/* All zeros disables; otherwise provide every field, with positive independent
 * global/per-IP rates and bursts and a bounded peer-IP table. */
typedef struct syntra_tcp_attempt_limits_t {
    uint32_t global_per_second, global_burst, per_ip_per_second, per_ip_burst, max_tracked_ips;
} syntra_tcp_attempt_limits_t;
typedef struct syntra_provider_gateway_config_t {
    syntra_view_t address, scope, private_key, bootstrap_methods, returning_methods;
    uint32_t server_key_id, allow_empty_bootstrap, allow_empty_returning;
    /* Returning-only: packed (be16 method length, method, u8 candidate count,
     * repeated be16 payload length + payload), zero count means one fixed payload.
     * A scoped entry starts with be16 zero, a counted outer returning method,
     * and u8 ordinary-handler flag (0 or 1), followed by the method entry above.
     * Candidate count bit 0x80 adds a be32 budget (1..120000 ms), followed
     * for scoped entries by a be32 top-level Protobuf method field number.
     * Both precede the payloads; the low seven bits remain the candidate count.
     * Up to 16 direct/scoped entries. Zero duration + empty table disables. */
    syntra_view_t terminal_methods;
    uint32_t terminal_read_ms;
    /* Zero selects 32; explicit limits are 1..256. Wildcard opt-in requires an explicit limit. */
    uint32_t max_connections, allow_wildcard_bind;
    /* Zero selects min(max_connections,16); nonzero must not exceed the effective limit. */
    uint32_t max_connections_per_ip;
    /* Zero preserves the default. Otherwise 1..120000 ms from full request receipt. */
    uint32_t max_request_budget_ms;
    syntra_tcp_attempt_limits_t attempt_limits;
} syntra_provider_gateway_config_t;
typedef struct syntra_provider_gateway_budget_config_t {
    uint32_t max_connections, max_executions;
    syntra_tcp_attempt_limits_t attempt_limits;
    uint32_t attempt_idle_ttl_ms;
} syntra_provider_gateway_budget_config_t;
/* A process-local pool (1..4096 sockets, 1..1024 execution slots). Optional
 * attempt config requires both limits and 1..86400000 ms idle TTL. Config is
 * borrowed; id is writable and disjoint. Close prevents new binds but does
 * not stop listeners, reset their budgets, or release their leases. */
int32_t syntra_sdk_provider_budget_open(const syntra_provider_gateway_budget_config_t *config, uint64_t *id);
/* Rates are attempts/second times 1,000,000 (0.01 becomes 10000). Exactly
 * representable: 0.000001..100000 in increments of 0.000001; no rounding.
 * Global burst: 1..100000; per-IP rate and burst: positive and no greater
 * than their global counterparts. Tracked IPs: 1..16384. */
typedef struct syntra_tcp_fractional_attempt_limits_t {
    uint64_t global_micros_per_second, per_ip_micros_per_second;
    uint32_t global_burst, per_ip_burst, max_tracked_ips;
} syntra_tcp_fractional_attempt_limits_t;
/* Same shared policy and ownership as budget_open. Legacy attempt_limits
 * must be all zero; attempts must be nonnull and TTL must be 1..86400000 ms.
 * Both inputs are borrowed, immutable, and disjoint from writable id. */
int32_t syntra_sdk_provider_budget_open_fractional(const syntra_provider_gateway_budget_config_t *config, const syntra_tcp_fractional_attempt_limits_t *attempts, uint64_t *id);
int32_t syntra_sdk_provider_budget_close(uint64_t id);
#define SYNTRA_PROVIDER_PERMIT_ON_ROUTE_MISS 0x80000000u
typedef struct syntra_provider_gateway_options_t {
    uint64_t budget;
    /* Optionally OR in SYNTRA_PROVIDER_PERMIT_ON_ROUTE_MISS. Admitted misses
     * invoke start with stage "permit_route_miss" and the exact path as input
     * (not the request payload). Complete as an RPC; success is denied. */
    uint32_t max_rpcs_per_socket;
    syntra_view_t media_directory, media_grants;
} syntra_provider_gateway_options_t;
typedef struct syntra_provider_peer_t {
    uint8_t ip[16]; /* TCP accept address; IPv4 is encoded as IPv4-mapped IPv6. */
    uint8_t handshake_hash[32];
    uint32_t verified; /* 0 during lookup; otherwise 1 and the hash is bound to verified Noise. */
} syntra_provider_peer_t;
typedef struct syntra_provider_info_t {
    syntra_bytes_t scope, principal;
    uint64_t connection, handle, epoch;
    uint32_t server_key_id;
    syntra_provider_peer_t peer;
} syntra_provider_info_t;
int32_t syntra_sdk_provider_gateway(const syntra_provider_gateway_config_t *config, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, uint64_t *id, uint16_t *port);
/* Live taken token only; Rust-allocated scope and principal must each be freed
 * once with syntra_free. Lookup and authorize have no principal; zero
 * handle/epoch means Bootstrap. In post-proof authorize, connection already
 * identifies the exact socket used by subsequent RPCs, even if Ready is never
 * sent. Do not treat lookup as verified. NULL info only checks RPC liveness. */
int32_t syntra_sdk_provider_info(uint64_t id, uint64_t token, syntra_provider_info_t *info);
/* Acknowledge stopped policy work once. OK code with a 32-byte key (lookup)
 * or nonempty <=256 byte UTF-8 principal (authorize); otherwise fail closed.
 * Terminal policy jobs use three extra start stages: terminal_observe,
 * terminal_outcome, and terminal_commit. Their input is empty for ordinary
 * observation, otherwise private owner[32], be64 expected revision, exact
 * counted method and counted outer method (be16 lengths; outer empty for direct).
 * Scoped commit then appends the original request bytes. Observation result:
 * u8 evidence kind (0 Unknown, 1 Active,
 * 2 OwnedCommitted, 3 OwnedPending, 4 OwnedOutcome, 5 HardDenied), u8 outcome,
 * be64 revision, be64 expected revision, owner[32]. Unused fields are zero.
 * Commit returns only stopped-work acknowledgement; fresh reads prove eligibility. */
int32_t syntra_sdk_provider_complete(uint64_t id, uint64_t token, int32_t code, syntra_view_t result);
/* Exposes the remaining native deadline of a live taken provider dispatch or
 * policy job. Callable just before the embedder starts that callback. */
int32_t syntra_sdk_provider_budget(uint64_t id, uint64_t token, uint64_t *remaining_ns);
/* Acknowledge the stopped terminal revision callback, transferring a revision
 * to that exact Rust request. OK is local command acceptance, not commit,
 * receipt write, remote observation, or joined cleanup. */
int32_t syntra_sdk_provider_retire(uint64_t id, uint64_t token, uint64_t revision);
/* Read-only check on a live taken wrapper token, after trusted classification.
 * A capped operation must match the receipt-time projection; INVALID on
 * mismatch, STALE on expiry/cancel. Does not authorize or acknowledge work.
 * Operation is borrowed for this call only (at most 512 bytes). */
int32_t syntra_sdk_provider_check_scoped_budget(uint64_t id, uint64_t token, syntra_view_t operation);
/* Same acknowledgment, scoped to a taken wrapper token and configured inner
 * operation. Native code retains the original outer method, payload and cutoff. */
int32_t syntra_sdk_provider_retire_scoped(uint64_t id, uint64_t token, uint64_t revision, syntra_view_t operation);
/* Published socket only; no delivery acknowledgment, offline queue or replay. */
int32_t syntra_sdk_provider_notify(uint64_t id, uint64_t connection, syntra_view_t payload);
/* Query an issued connection ID. INCOMPLETE means the socket still exists;
 * OK means the socket is closed or the ID no longer has an owner. Neither is
 * a per-generation callback or execution join. */
int32_t syntra_sdk_provider_socket_closed(uint64_t id, uint64_t connection);
/* One immutable opaque group (1..64 bytes) and nonzero epoch during the live
 * verified Returning authorize token only. Neither is wire metadata. */
int32_t syntra_sdk_provider_set_scope(uint64_t id, uint64_t token, syntra_view_t group, uint64_t epoch);
/* Abort and join the listener-local snapshot of the exact opaque group below
 * epoch, optionally also all not-yet-classified accepted sockets. No retained
 * origin, durable epoch floor, or join of separately registered Go cleanup.
 * A concurrent group wait returns BUSY without fencing. */
int32_t syntra_sdk_provider_close_group_before(uint64_t id, syntra_view_t group, uint64_t epoch, uint32_t unclassified, uintptr_t ctx, syntra_sdk_probe_fn probe);
/* Fence and join exact Returning handle+epoch on this listener's scope/key ID.
 * Timeout retains matching owners. Withdraw durable authority first: this is
 * not a persistent enrollment tombstone or a distributed/durable receipt. */
int32_t syntra_sdk_provider_close_generation(uint64_t id, uint64_t handle, uint64_t epoch, uintptr_t ctx, syntra_sdk_probe_fn probe);
/* As above, but preserve at most the exact live SDK terminal reservation
 * matching the 32-byte private persisted owner. On OK, retained=1 means that
 * one socket and its work were excluded from the join. No receipt attestation.
 * A missing/stale/mismatched owner takes the ordinary abortive path. */
int32_t syntra_sdk_provider_close_generation_owned(uint64_t id, uint64_t handle, uint64_t epoch, syntra_view_t owner, uintptr_t ctx, syntra_sdk_probe_fn probe, uint32_t *retained);
/* Reporting variants: on OK, joined counts distinct selected connection IDs
 * whose native and SDK work joined, including otherwise-closed sockets with
 * pending SDK work. Each call selects anew; errors attest no join. These do
 * not wait for separately registered Go cleanup. Output slots must be aligned,
 * writable, disjoint from one another and inputs, and exclusive for this call. */
int32_t syntra_sdk_provider_close_group_before_report(uint64_t id, syntra_view_t group, uint64_t epoch, uint32_t unclassified, uintptr_t ctx, syntra_sdk_probe_fn probe, uint64_t *joined);
/* An empty owner view requests ordinary closure. On OK, retained=1 means the
 * matching terminal socket was excluded from joined, not that it is still live. */
int32_t syntra_sdk_provider_close_generation_report(uint64_t id, uint64_t handle, uint64_t epoch, syntra_view_t owner, uintptr_t ctx, syntra_sdk_probe_fn probe, uint64_t *joined, uint32_t *retained);
/* Same selection and output-slot rules as the count reports. On OK, joined
 * owns the distinct listener-local connection IDs as consecutive little-endian
 * uint64_t values, in unspecified order (len is in bytes). For an empty join
 * or on error, joined is {NULL, 0} with valid output slots. Release nonempty
 * results once with syntra_free(joined.data, joined.len). The probe must not
 * access outputs. The generation variant uses the same owner/retained rules. */
int32_t syntra_sdk_provider_close_group_before_connections(uint64_t id, syntra_view_t group, uint64_t epoch, uint32_t unclassified, uintptr_t ctx, syntra_sdk_probe_fn probe, syntra_bytes_t *joined);
int32_t syntra_sdk_provider_close_generation_connections(uint64_t id, uint64_t handle, uint64_t epoch, syntra_view_t owner, uintptr_t ctx, syntra_sdk_probe_fn probe, syntra_bytes_t *joined, uint32_t *retained);
/* One generation-fenced observation. Same probe lifetime as ready/call. On OK
 * inspect grpc_code, generation, has_data and local loss counters; free the
 * returned data once with syntra_free. Cancellation does not replay a notice. */
int32_t syntra_sdk_next_notification(uint64_t id, uintptr_t ctx, syntra_sdk_probe_fn probe, syntra_managed_result_t *result);
/* Same read and ownership contract, with a disjoint writable kind output.
 * On OK with grpc_code 0, kind distinguishes payload (even empty), loss-only,
 * and end of stream. Drop counters are cumulative for all three. */
#define SYNTRA_SDK_NOTIFICATION_PAYLOAD 1u
#define SYNTRA_SDK_NOTIFICATION_LOSS 2u
#define SYNTRA_SDK_NOTIFICATION_CLOSED 3u
int32_t syntra_sdk_observe_notification(uint64_t id, uintptr_t ctx, syntra_sdk_probe_fn probe, syntra_managed_result_t *result, uint32_t *kind);

/* Required recovery on a protected Returning connection, one durable stream.
 * All three config views are nonempty and <=1024 bytes. The namespace is
 * application provisioned and must not be reused across unrelated authorities.
 * Uses an existing durable record; no live-only or snapshot fallback. */
typedef struct syntra_sdk_recovery_config_t {
    syntra_view_t principal_scope, stable_stream, selector;
} syntra_sdk_recovery_config_t;
typedef struct syntra_sdk_recovery_request_t {
    uint32_t operation;
    uint64_t connection_generation, generation, expected_generation;
    syntra_view_t principal_scope, stable_stream, checkpoint, predecessor, data;
} syntra_sdk_recovery_request_t;
typedef struct syntra_sdk_recovery_output_t {
    uint64_t generation;
    uint8_t *checkpoint;
    uintptr_t checkpoint_capacity, checkpoint_len;
    uint8_t *state;
    uintptr_t state_capacity, state_len;
} syntra_sdk_recovery_output_t;
typedef struct syntra_sdk_recovery_status_t {
    uint32_t state, failure;
    int32_t rpc_code;
    uint64_t generation;
} syntra_sdk_recovery_status_t;
#define SYNTRA_GO_RECOVERY_LOAD 1u
#define SYNTRA_GO_RECOVERY_COMMIT 2u
#define SYNTRA_GO_RECOVERY_RESTORE 3u
#define SYNTRA_GO_RECOVERY_APPLY 4u
#define SYNTRA_GO_RECOVERY_ABSENT 1
#define SYNTRA_GO_RECOVERY_UNAVAILABLE 2
#define SYNTRA_GO_RECOVERY_CORRUPT 3
#define SYNTRA_GO_RECOVERY_CONFLICT 4
#define SYNTRA_GO_RECOVERY_COMMIT_UNKNOWN 5
#define SYNTRA_GO_RECOVERY_OVER_LIMIT 6
/* Work callbacks are serialized off the runtime executor. Inputs are borrowed
 * until return. Never retain pointers or write beyond output capacities. Load
 * returns ABSENT or writes both lengths and a nonzero provider generation.
 * Commit conditionally and durably replaces full state and position; expected
 * generation 0 means absence, otherwise predecessor is the expected checkpoint.
 * An exact duplicate is a successful no-op. Only return OK after durability;
 * after any uncertain write return COMMIT_UNKNOWN (including unknown callback
 * statuses). Restore consumes the durable record; Apply receives a batch delta
 * and writes only state_len and full replacement state. Neither may publish
 * irreversible effects. Callbacks must bound their work and never join this
 * owner from a callback. Joined close waits even for late callback completion.
 * Construction failure does not take the cookie. After success drop_owner
 * releases it once, only after all callback work has stopped. */
typedef int32_t (*syntra_sdk_recovery_work_fn)(uintptr_t, syntra_sdk_recovery_request_t, syntra_sdk_recovery_output_t *);
int32_t syntra_sdk_open_recovery(const syntra_managed_config_t *config, const syntra_sdk_recovery_config_t *recovery, uintptr_t cookie, syntra_sdk_recovery_work_fn work, syntra_sdk_drop_fn drop_owner, uint64_t *id);
/* Returning only. Joins and callback adoption follow syntra_sdk_open_recovery. */
int32_t syntra_sdk_open_tcp_routes_recovery(const syntra_managed_config_t *config, const syntra_tcp_route_policy_t *policy, const syntra_sdk_recovery_config_t *recovery, uintptr_t cookie, syntra_sdk_recovery_work_fn work, syntra_sdk_drop_fn drop_owner, uint64_t *id);
/* Same TCP empty-hello and optional route contract, Returning only. Recovery
 * negotiation, callback ownership and joined close are unchanged. */
int32_t syntra_sdk_open_tcp_recovery_empty_hello(const syntra_managed_config_t *config, const syntra_tcp_route_policy_t *policy, const syntra_sdk_recovery_config_t *recovery, uintptr_t cookie, syntra_sdk_recovery_work_fn work, syntra_sdk_drop_fn drop_owner, uint64_t *id);
/* Status states: disabled 0, waiting 1, restoring 2, restored 3, failed 4.
 * Failure kinds: commit unknown 1, storage unavailable 2, corrupt 3, conflict
 * 4, limit 5, new recovery required 6, other 7. Generation is local to the
 * interactive owner, not a provider epoch or durable receipt. */
int32_t syntra_sdk_recovery_status(uint64_t id, syntra_sdk_recovery_status_t *out);

/* Host source for the protected Returning provider gateway. The request is
 * borrowed for the callback. All caller binding fields are Rust-confirmed.
 * `identity` carries the raw selector for authorize/capture, stable identity
 * otherwise. Operations: authorize=1, capture=2, current_generation=3,
 * validate_issued=4, replay=5, snapshot=6, snapshot_page=7. */
typedef struct syntra_sdk_host_recovery_request_t {
    uint32_t operation, hook, wait_ms, server_key_id, max_batches, max_entry_total_bytes, max_entry_bytes, index, snapshot_pages, snapshot_page_bytes;
    uint64_t connection, handle, epoch, generation;
    syntra_view_t scope, principal, identity, boundary, checkpoint, marker, snapshot_key, snapshot_boundary;
    syntra_provider_peer_t peer;
} syntra_sdk_host_recovery_request_t;
typedef struct syntra_sdk_host_recovery_result_t {
    uint64_t generation;
    uint32_t pages, page_bytes;
    uint8_t *data;
    uintptr_t capacity, used;
} syntra_sdk_host_recovery_result_t;
/* Data is borrowed writable only through capacity. Counted fields are u32 BE
 * length followed by bytes: capture writes identity/boundary; snapshot writes
 * key/boundary; snapshot page writes raw bytes. Replay writes result/marker,
 * u32 count, then for each batch u64 generation and predecessor/result/payload.
 * The status is 0 or typed source status 1..10 (see RecoverySourceError in Go).
 * Run promptly, never reenter/join the owner from a source callback. Work may
 * outlive the receipt budget and still occupies a lease until return. */
typedef int32_t (*syntra_sdk_host_recovery_work_fn)(uintptr_t, syntra_sdk_host_recovery_request_t, syntra_sdk_host_recovery_result_t *);
int32_t syntra_sdk_provider_gateway_recovery(const syntra_provider_gateway_config_t *config, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, syntra_sdk_host_recovery_work_fn work, uint64_t *id, uint16_t *port);
/* Protected Returning media on the provider gateway. Same callback adoption
 * as syntra_sdk_provider_gateway. Directory is an absolute UTF-8 private local
 * directory (1..4096 bytes). Grants are 1..1024 concatenated entries:
 * be16 principal length, exact UTF-8 principal, object[16], be64 version,
 * access byte (read=1, upload=2, or both). No wildcards or duplicate keys.
 * Views are borrowed only at bind. Empty Returning hello, terminal receipts,
 * and overlapping application media routes are rejected. */
int32_t syntra_sdk_provider_gateway_media(const syntra_provider_gateway_config_t *config, syntra_view_t directory, syntra_view_t grants, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, uint64_t *id, uint16_t *port);
/* Additive bind with the same ownership contract. Options must be nonnull and
 * are borrowed. Budget 0 means no shared pool; otherwise local attempt limits
 * must be zero and max_connections may be up to 4096. Per-socket RPCs: 0 for
 * default runtime capacity, or 16..1024. Recovery work and media are exclusive. */
int32_t syntra_sdk_provider_gateway_with_options(const syntra_provider_gateway_config_t *config, const syntra_provider_gateway_options_t *options, uintptr_t handlers, syntra_sdk_start_fn start, syntra_sdk_drop_fn finish_cookie, syntra_sdk_drop_fn drop_owner, syntra_sdk_host_recovery_work_fn work, uint64_t *id, uint16_t *port);
/* Local publication of an already recoverably issued batch. No offline queue
 * or delivery receipt. `out` is source status, independent of the ABI return. */
int32_t syntra_sdk_host_recovery_publish(uint64_t id, syntra_view_t principal, syntra_view_t identity, uint64_t generation, syntra_view_t predecessor, syntra_view_t checkpoint, syntra_view_t data, int32_t *out);

/* Go SDK client lifecycle and media (additive). Use SYNTRA_MANAGED lane/action
 * constants. Status never starts a dial; control may return PENDING before the
 * client is registered. Signals affect both lanes but do not join or replay.
 * Bulk calls are Returning only; PENDING admission has submitted no RPC. */
int32_t syntra_sdk_lane_status(uint64_t id, uint32_t lane, syntra_lane_status_t *status);
int32_t syntra_sdk_client_control(uint64_t id, uint32_t action);
int32_t syntra_sdk_call_bulk(uint64_t id, syntra_view_t method, syntra_view_t payload, uint32_t timeout_ms, uintptr_t ctx, syntra_sdk_probe_fn probe, int32_t *rpc_code, syntra_bytes_t *result);

/* Returning only. Same manifest, path and scope limits as managed transfers.
 * No callbacks. A successful start reserves one of two transfer slots until
 * release; cold PENDING admission starts no worker. Upload uses the host's
 * checkpoint; download retains the scoped SQLite checkpoint and exports to a
 * trusted new staging path (no overwrite). Only publish it after a successful
 * result. A failed/cancelled export can leave a partial file; the caller owns
 * cleanup. Resume explicitly with the same pinned manifest and private inputs.
 * Status yields counters on OK or PENDING; only OK includes a terminal code.
 * Repeated terminal reads are nondestructive. Cancel is local, not rollback.
 * Release returns PENDING for a running worker, STALE for an unknown token.
 * Joined client close cancels, joins and discards all transfer results. */
int32_t syntra_sdk_upload(uint64_t id, const syntra_manifest_t *manifest, syntra_view_t source_path, uint64_t *token);
int32_t syntra_sdk_download(uint64_t id, const syntra_manifest_t *manifest, syntra_view_t database_path, syntra_view_t store_scope, syntra_view_t destination_path, uint64_t *token);
int32_t syntra_sdk_transfer_status(uint64_t id, uint64_t token, syntra_progress_t *progress, int32_t *rpc_code);
int32_t syntra_sdk_transfer_cancel(uint64_t id, uint64_t token);
int32_t syntra_sdk_transfer_release(uint64_t id, uint64_t token);
#ifdef __cplusplus
}
#endif
#endif
