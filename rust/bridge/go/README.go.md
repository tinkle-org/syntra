# Syntra Go SDK

Package `syntra` serves and calls RPCs over protected TCP or WSS. TCP supports
provider-backed routing, terminal receipts, negotiated recovery, and
resumable media with a separate client lane. Go handlers exchange opaque `[]byte` payloads;
Rust owns the connection, encryption, and Protobuf framing, so the SDK needs
neither `protoc` nor a Go Protobuf runtime.

## Install

Choose a `go/v…` tag from [Syntra releases](https://github.com/tinkle-org/syntra/releases).
From your application's Go module, use the version without the `go/` prefix:

```sh
go get github.com/tinkle-org/syntra/go@vX.Y.Z
```

Import `"github.com/tinkle-org/syntra/go"` as `syntra`. Go fetches the headers
and both native archives from the tagged `go/` tree. To build from source, see
[Test a checkout](#test-a-checkout).

- **Targets:** Linux `amd64` and `arm64` with glibc 2.36 or later. musl, macOS,
  and Windows are not supported Go targets.
- **Build tools:** Go 1.23 or later, `CGO_ENABLED=1`, and a C compiler/linker
  for the target (`CC`, e.g. `gcc`). A packaged tag needs neither Rust nor Cargo.
  There is no pure-Go fallback.
- **Private access:** If the repository is private, configure Git credentials
  with read access and include `github.com/tinkle-org/syntra` in `GOPRIVATE`
  before fetching. With Go's default settings this bypasses the public proxy
  and checksum database for this repository; it does not grant access.

## Make a returning call

For a single enrollment, use `Listen` and `Open` over TCP or `ListenWSS` and
`OpenWSS` over WSS. Provision trust before connecting. No client learns trust
from the endpoint or falls back to another mode or carrier after a failed proof.

| Input | What to provision |
| --- | --- |
| `Enrollment` on both peers | The same byte-exact UTF-8 `Scope` (1–255 bytes), `ServerKeyID`, nonzero 8-byte `Handle`, nonzero `Epoch`, independent nonzero 32-byte `AuthorizationKey`, and explicit `Credential` (1–8192 bytes). |
| `ServerConfig` | A specific numeric `IP:port` (port `0` for an assigned port; no wildcard binds), the server's X25519 `PrivateKey`, and `Handlers`. `Listen` snapshots 1–64 exact, case-sensitive method paths: registering `/example.Service/Echo` does not authorize `/example.Service/echo` or any other method. |
| `ClientConfig` | The trusted numeric server address and `ServerPin`: the 32-byte X25519 **public** key, not the private key or authorization key. Do not learn the pin from the connection. |

Generate the server key with `crypto/ecdh` (`ecdh.X25519().GenerateKey(rand.Reader)`)
and independent random secrets with `crypto/rand`. Keep the private key on the
server. Store enrollment secrets securely; do not hard-code production keys or
credentials or regenerate them on each dial. To replace an enrollment or
allowlist, shut down the listener and open a new one.

The runnable [echo example](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/example_test.go)
registers one `syntra.Handler` and calls it on loopback. Read the bound address
with `Server.Addr()`. `Open` starts the client without waiting for authentication;
use `Client.WaitReady(ctx)` before `Client.Call(ctx, method, payload)`.

## Supported combinations

Each row describes a specific configuration. Rows are not a promise that the
listed features compose or that carriers have the same capabilities. See the
[verification matrix](#verification-matrix) for test coverage.

| Go listener | Go client | What it serves |
| --- | --- | --- |
| `Listen` | `Open` | One TCP returning enrollment and an exact handler table. |
| `ListenGateway` | `OpenBootstrap`, `Open` | TCP bootstrap and returning routes, with an in-memory peer registry. |
| `ListenProviderGateway` | `OpenBootstrap`, `Open` | TCP bootstrap and returning routes backed by application authority. |
| `ListenProviderGateway` with `Terminal` | `Open` with `Call` | Direct and wrapper-scoped terminal operations on returning TCP. |
| `ListenProviderGateway` with the matching empty-hello opt-in | `OpenBootstrapTCPEmptyHello`, `OpenTCPEmptyHello` | Pinned TCP RPCs with a zero-length hello credential, either via `Address` or an explicit route policy. |
| `ListenProviderGateway` with `Media` | `Open` with `StartUpload` / `StartDownload` | Returning-only native SQLite media service with a nonempty hello; can share the listener with ordinary Go routes. |
| `ListenProviderGatewayWithRecovery` | `OpenWithRecovery` | Negotiated recovery on the returning interactive lane. |
| `ListenWS` | `OpenWS` | One returning enrollment on loopback WebSocket. For local development only. |
| `ListenWSS` | `OpenWSS` | One WSS returning enrollment. No bootstrap, gateway, terminal receipts, recovery, or media lane. |

The media lane is available on returning TCP clients, including routed clients.
Its socket uses the same provisioned identity and authenticates independently.
It does not grant extra permissions or use a separate server-side route table.
Transfers require the peer to serve the media RPCs, for example with the
[provider gateway media host](#host-media-on-a-provider-gateway).

### Explicit TCP client routes

For nonempty credentials, use `OpenTCPRoutes`, `OpenBootstrapTCPRoutes`, or
`OpenTCPRoutesWithRecovery` instead of the corresponding single-address
constructor. For an empty credential, use the
[explicit empty-hello constructors](#pinned-tcp-with-an-empty-hello).

Leave the client's `Address` empty and supply a `TCPRoutePolicy`: an ordered
list of `Routes` and a separately provisioned `Allowlist` (1–256 entries each).
Each path specifies `TCPDirect`, `TCPSOCKS5`, or `TCPHTTPConnect` and a numeric
dial address. A proxy path also needs a target IP or ASCII hostname and port.
Hostnames are sent to the proxy, not resolved by the SDK. The allowlist must
match the kind, dial address, and proxy target; it does not contain credentials.

All paths use the **same independently provisioned Syntra identity** and
encrypted TCP carrier. Returning's interactive and on-demand media lanes each
start at the first route and rotate independently across eligible attempts.
Bootstrap is interactive-only. Proxy or Syntra authentication failures detected
by Rust block automatic retry on that lane. No RPC is replayed, no direct path
is inferred, and WSS, WS, and candidate HTTP carriers are not route options.

An authenticated SOCKS5 or CONNECT proxy receives its own credentials in
**cleartext on the proxy hop**. Use only a trusted proxy and network. Never send
the Syntra hello credential or enrollment key as proxy credentials; the
encrypted Syntra handshake and hello still run after tunnel establishment.

## Provider gateway and routing

Use `ListenProviderGateway(ProviderGatewayConfig)` when the application owns
enrollment and authorization. Both modes share a numeric TCP address, scope,
server key ID, and X25519 key. Provision the matching pin independently on each
client. The listener snapshots `BootstrapHandlers` and `ReturningHandlers`, up
to `MaxProviderRoutes` (256) mode/path pairs including terminal or media paths. Paths are
exact and case-sensitive (`/package.Service/Method`); the same path can have a
different handler in each mode. An empty table disables that mode unless
returning has terminal routes, recovery, or media configured.

- `MaxConnections` caps accepted handshakes, live connections, and teardown.
  Set 1–256, or leave it at zero for 32. Binding `0.0.0.0` or `::` also requires
  `AllowWildcardBind` and an explicit `MaxConnections`.
- `MaxConnectionsPerIP` caps concurrent sockets from one observed TCP peer IP.
  Set 1 through the effective `MaxConnections`, or leave it at zero for the
  lesser of 16 and that total. Excess sockets are closed before handshake reads.
  Clients behind the same NAT or TCP proxy can share one cap; forwarded headers
  do not affect it.
- `AttemptLimits` optionally adds listener-local global and per-IP token buckets.
  Set `GlobalPerSecond`, `GlobalBurst`, `PerIPPerSecond`, `PerIPBurst` and
  `MaxTrackedIPs` explicitly. Rates are attempts per second, both buckets start
  full, global rates and bursts are 1–100,000, per-IP values cannot exceed their
  global counterparts, and the IP table holds 1–16,384 entries. A socket that
  passes both buckets consumes one token from each, before the concurrent
  per-IP check or any handshake read. A rejected socket is closed without a
  wire response. At table capacity, an untracked IP is refused until a bucket
  has fully refilled and can be reclaimed; denied attempts do not extend expiry.
  Nil leaves rate limiting disabled; the concurrent caps still apply. This
  controls admitted TCP attempts, not packets, the OS backlog, or traffic
  across separate listeners or processes.
- `MaxRequestBudget` caps each request in Rust from complete-frame receipt,
  before permission and wrapper classification. Specify 1 ms to 120 s in whole
  milliseconds. Zero uses the protocol default.

`MaxConnections` does not resize the independent dispatch queues or the 16
concurrent Go RPC handler slots per listener; policy callbacks have separate bounds.

The observed `PeerIP` is available in lookup and verified channel context; the
verified channel also includes the Noise handshake hash. Neither proves an
enrolled client identity in Bootstrap. Callback contexts reflect Rust's cutoffs.

`GatewayProvider` separates channel authentication from per-call authorization:

1. **`Lookup` (returning only):** Resolve the current nonzero authorization key
   by `ReturningSelector` (`Scope`, `ServerKeyID`, and the handle/epoch pair).
   This selector is unproved. Do not bind a principal or perform effects here.
2. **`Authorize` or `AuthorizeWithConnection`:** After channel proof, validate the encrypted hello credential
   and return an application principal (nonempty UTF-8, at most 256 bytes). A
   bootstrap channel has no enrolled client identity. The SDK clears the
   credential slice when the callback returns; do not retain it. The gateway
   denies empty hellos by default, before calling `Authorize`. See the
   [separate client and listener opt-ins](#pinned-tcp-with-an-empty-hello).
3. **`Permit`:** Check current authority for each Go-dispatched RPC before its
   handler runs. Use `GatewayRequestFromContext(ctx)` in the handler for the
   verified channel, principal, and socket. Never use a payload identifier as
   authenticated identity. Fence application effects at commit time; `Permit`
   alone cannot do that. Built-in media checks `MediaHostConfig.Grants`
   instead, inside the native storage transaction.

### Socket lifecycle and application presence

Set `GatewayProvider.AuthorizeWithConnection` instead of `Authorize` to get
`GatewayAuthorization.Connection` before Ready. The same handle appears in
later RPCs on that socket, but an RPC is not required to track it. Validate
the verified channel and the hello as usual. If admission requires registering
external state, complete that registration before returning the principal;
return an error if it fails. `Notify` is unavailable until Ready is published.

Call `admission.RegisterCleanup(fn)` before creating external state if you
need to remove it on disconnect. Capture the exact registration key (not the
hello credential), and remove only that key. The SDK calls `fn` once after
both authorization exits and the local socket closes, even if authorization
fails or the client never receives Ready. Use a fresh, bounded context for
external cleanup. One pending cleanup per socket is allowed, and at most
`MaxConnections` per listener (32 by default); registration fails with
`ErrBusy` at that limit. A callback that does not return keeps its slot.

Retain the returned `*GatewayCleanup` and call `Wait(ctx)` from a separate
goroutine or lifecycle owner to join it and get its result. Canceling the wait
does not cancel cleanup. Server shutdown, generation close, and authorization
group close do not join these Go callbacks. Cleanup can overlap with winding-down RPC
handlers; it is not proof of stopped effects. Use application expiry or
reconciliation for unknown registration outcomes and process crashes.

`GatewayRequest.Connection.Notify` queues an ordinary notification on that
exact live socket. Success means local enqueue, not delivery. There is no
fan-out, offline queue, or retargeting after reconnect. On the client, read
ordinary notifications with `NextNotification(ctx)` on the interactive lane.
Check `Kind` and the generation's cumulative drop counters: `NotificationPayload`
may contain an empty payload, `NotificationLoss` has no payload or error, and
`NotificationClosed` returns `io.EOF`. Canceling a pending read leaves the next
notice available to another read.

`GatewayConnection.WaitSocketClosed(ctx)` waits for the listener to
observe closure of that exact local TCP socket. Canceling the context stops
only the wait. The method does not initiate closure or follow a reconnect;
success does not join handlers or callbacks or prove rollback of any effects.

Use this signal to discard per-socket state. A socket can remain open while
the peer is unreachable, and closing one socket does not mean the account is
offline. Keep presence expiry and aggregation across sockets in application
policy.

Withdraw durable authority first, then call `Server.CloseGeneration(ctx, gen)`
to fence and join that exact returning handle and epoch on this listener,
including handshakes that have entered lookup. It is not a persistent tombstone
or a cross-listener closure receipt. On timeout, matching work remains fenced
until it stops; call again to join. Generation close does not cover unclassified
handshakes. Callbacks may run concurrently. Honor
cancellation, and do not wait for a join from a callback it must join.

### Close an authorization group by epoch

In `AuthorizeWithConnection`, verify current application authority, then call
`admission.SetAuthorizationScope(syntra.AuthorizationScope{Group: group, Epoch: epoch})`
before returning the principal. Use 1–64 opaque bytes for `Group` and a nonzero
epoch. Returning sockets can be classified once; Bootstrap cannot be assigned
a group. If a Returning socket needs group fencing, require successful scope
assignment before admitting it. This metadata does not grant access, appear on
the wire, or change the enrollment generation.

After committing durable source denial, call
`Server.CloseAuthorizationBefore(ctx, cutoff, options)`. It aborts and joins
the listener-local snapshot of matching sockets with epochs **strictly below**
`cutoff.Epoch`. With `AbortUnclassified: true`, it also aborts accepted sockets
whose classification is not yet known, including those that have not sent their
first byte. Established Bootstrap, classified other groups, and current or
newer epochs are spared. A selected handshake cannot install a late scope or
continue to Ready. With the option off, unclassified sockets are outside the
snapshot; use the option if an in-flight check may have read old authority.

The group close joins selected native sockets and SDK-owned callbacks. It
never preserves a terminal origin; owner-retaining close remains a separate
exact-generation operation. Separately registered Go cleanup must be joined
with `GatewayCleanup.Wait`. A timeout leaves selected sockets fenced; retry
takes a new snapshot. At most one group close waits per listener; a concurrent
call returns `ErrBusy` without fencing. New accepts rely on application
authority. This is not a persistent epoch floor, distributed closure receipt,
or proof of rollback.

### Read joined closure reports

Use `CloseGenerationReport`, `CloseAuthorizationBeforeReport`, or
`CloseGenerationWithTerminalOwnerReport` when you need an exact count. On
success, `GatewayCloseReport.JoinedCount` counts distinct connections in the
Rust snapshot whose native socket and SDK-owned work have joined. It includes
selected connections with pending SDK work even if their TCP socket already
closed, and counts each connection once. With `AbortUnclassified`, it also
includes selected accepts that never reached a Go callback. Do not derive this
count from a Go connection snapshot or from `WaitSocketClosed`.

Use `CloseGenerationConnectionsReport`, `CloseAuthorizationBeforeConnectionsReport`,
or `CloseGenerationWithTerminalOwnerConnectionsReport` to also get the exact
`JoinedConnections` in that same snapshot. To count distinct sockets across
the SDK join and separately joined Go cleanup, take the union using a
`map[GatewayConnection]struct{}` keyed by the identities from the report and
the cleanup registrations' `GatewayAuthorization.Connection`. Do not add the
two counts: a socket may appear in both. The identities are process-local, not
durable receipts.

Timeout or cancellation returns no report and does not undo fencing. Retrying
selects again: matching work still registered is joined, work that has already
left the Rust registry is not counted, and a successful retry can report zero.
Counts are per call, not cumulative or deduplicated across concurrent calls.
Join application cleanup separately with `GatewayCleanup.Wait` before issuing an
application-level joined receipt. If `TerminalRetained` is true, that socket and
its work were excluded from the join, count, and identity list. The original terminal
budget still applies. If the application requires full closure, let the
terminal path retire, then use ordinary generation close to join any remaining
SDK work and wait for its application cleanup. `WaitSocketClosed` alone does
not join either kind of work.

### Pinned TCP with an empty hello

Use `OpenBootstrapTCPEmptyHello` or `OpenTCPEmptyHello` (Returning) with an
empty `Credential` and a trusted server pin, key ID, and exact scope. Returning
still requires a valid handle, epoch, and authorization key; Bootstrap proves no
enrolled client identity. The chosen mode and empty hello apply to every attempt.
There is no fallback to another mode, credential, or carrier.

With zero-value `TCPEmptyHelloOptions`, the client dials `cfg.Address` directly.
To use a [`TCPRoutePolicy`](#explicit-tcp-client-routes), set `Routes` and leave
`cfg.Address` empty. An `Address` and `Routes` together are invalid. For
Returning, `Recovery` requires a peer that negotiates recovery on the
interactive lane. `WaitReady` is not a durable restore receipt; check
`RecoveryStatus`. Bootstrap is interactive-only and rejects `Recovery`.

On the provider listener, independently set `AllowEmptyBootstrap` or
`AllowEmptyReturning` for the desired mode. The flag lets the zero-length
credential reach `Authorize` after channel proof; `Authorize` still has to bind
an application principal and `Permit` still controls each call. Only enable
empty Bootstrap for methods that do not require an enrolled identity or that
check a separate application grant before privileged effects. Ordinary open
functions still require nonempty credentials (`OpenBootstrap`: 32–8192 bytes).
WS/WSS and static-token listeners do not offer an empty-hello opt-in.

### Bootstrap and returning gateway

The in-memory `ListenGateway(GatewayConfig)` instead uses a configured bootstrap
bearer and two nonempty, disjoint route tables. Validate the application's
enrollment grant, not just the bearer, before calling `Server.AddPeer`. The
client then closes its bootstrap connection and opens a new returning one.
`ReturningPeer(ctx)` gives a returning handler its authenticated handle.

The gateway remembers at most 32 distinct handles over its lifetime. `RevokePeer`
fences the handle and signals cancellation without joining running callbacks;
the handle stays reserved until the listener ends. `NotifyPeer` can enqueue only
when exactly one eligible live socket matches. A new listener starts with an
empty registry. See the [two-peer test fixture](https://github.com/tinkle-org/syntra/tree/HEAD/rust/bridge/go/tests/twopeer)
for an application-defined enrollment grant.

## Terminal receipts

Set `ProviderGatewayConfig.Terminal` to configure 1–16 terminal operations total,
counting direct `TerminalReceiptConfig.Methods` and each wrapper's scoped
`Methods`. A direct method or wrapper outer path must not also appear in
`ReturningHandlers` or in the other terminal table. Call the exact direct or
outer path with `Client.Call`. Each `TerminalMethod` has either a `Fixed`
payload (which may be empty) or 1–8 `Outcomes` selected by a durable, one-based
outcome ID. Receipts must be non-sensitive and fit a 1,024-byte encoded result
frame. Set `ReadTimeout` to a whole number of milliseconds from 100 to 250.

- After `Permit`, `ExpectedRevision` validates the request and reads the expected
  active revision from trusted authority without mutating it.
- `TerminalAuthority.Commit` compares that revision and durably records the
  withdrawal with the SDK-issued private `TerminalTransition.Owner`. For
  selected outcomes, persist the effect and immutable outcome ID under that
  owner. Never send or log the owner token.
- `TerminalAuthority.Observe` must read current authority, including ordinary
  binding checks (`nil` transition) on returning connections. A receipt requires
  fresh evidence from stored state for the exact owner and expected revision,
  with a newer revision: `TerminalOwnedCommitted` for fixed payloads or
  `TerminalOwnedOutcome` for selected payloads. Pending, unknown, or hard-denied
  evidence cannot justify a receipt.

Returning from `Commit` is not proof. The SDK attempts at most one correlated
protected write on the retiring socket; it does not wait for a peer
acknowledgment. A lost reply does not imply rollback. Reconcile with durable
authority rather than retrying the mutation.

Use `CloseGenerationWithTerminalOwner` only with the private owner recorded
by the conditional transition. The call joins the other work for that
generation and may leave just the matching socket to Rust under its original
cutoff. `TerminalRetained` excludes that socket from the join; it does not prove
receipt write or delivery. Ordinary closure and superseding denial still fence it.

For a wrapper, register its exact outer path in `TerminalReceiptConfig.Wrappers`.
After `Permit` allows the outer RPC, `Classify` inspects an isolated copy of the
opaque payload under the original request deadline. It must not perform effects
or retain the slice. A nonempty key selects an operation configured under that
wrapper only; it does not register a separate wire route. The SDK calls
`Permit` again with that key as the method argument and the outer wire path in
`GatewayRequest.Method`, then calls `ExpectedRevision` before reservation.

`ExpectedRevision` sees the unmodified outer payload and original request
deadline. For a scoped transition, `Commit` receives the original bytes as
`TerminalTransition.OuterPayload`, with `OuterMethod` naming the wire path and
`Method` naming the scoped operation. `Observe` does not receive the payload.
Commit uses the bounded terminal cutoff within the original deadline.

Set `TerminalMethod.RequestBudget` for a direct or scoped terminal operation to
cap its request from complete-frame receipt. Rust takes the minimum of that cap
and the existing wire/default/deployment deadline **before the first `Permit`**.
Zero leaves the deadline unchanged. Go callback contexts mirror the remaining
Rust deadline; cancellation and the native execution lease still apply to the
whole request, including a callback that has not yet stopped.

For a capped scoped operation, also set the wrapper's `BudgetMethodField` to
the existing top-level Protobuf method-string field number (e.g. `2` for
`InitConnect`). Rust examines at most 32 top-level field headers, skips nested
contents, and uses the exact configured method string only to select timing.
A missing, malformed, duplicate, or out-of-bound field supplies no timing hint.
`Classify` still runs only after outer `Permit` and must fully validate the
call. If it selects a capped operation, the receipt-time hint must match before
inner `Permit`, revision lookup, or retirement can proceed. An ordinary wrapper
request that does not match a capped method keeps its original deadline.

Only `"", nil` can choose the optional `Ordinary` handler, which sees the
original payload and must not perform a terminal operation. Without `Ordinary`,
that branch is denied. Classification errors, unknown keys, and denied scoped
permits never fall back.

## Host media on a provider gateway

Set `Media` on `ProviderGatewayConfig` **before** calling
`ListenProviderGateway`. Use the same application-owned `Lookup` and
`Authorize` as for returning Go RPCs. Both client sockets must prove the
enrollment and pass the encrypted hello credential check independently.
Provision a stable, nonanonymous principal per account; never reassign it.

```go
cfg.Media = &syntra.MediaHostConfig{
    Directory: mediaDirectory, // pre-provisioned private local directory
    Grants: []syntra.MediaGrant{
        {Principal: uploader, Object: objectID, Version: version, Upload: true},
        {Principal: reader, Object: objectID, Version: version, Read: true},
    },
}
server, err := syntra.ListenProviderGateway(cfg)
```

Supply 1 to `MaxMediaHostGrants` (1,024) distinct `(Principal, Object, Version)`
tuples. The principal must match the UTF-8 value returned by `Authorize`
byte for byte (1–256 bytes); `"anonymous"` is reserved. `Object` is a 16-byte ID,
`Version` is nonzero, and each tuple must set `Read`, `Upload`, or both. Set both
flags in one entry when needed; duplicate tuples and wildcards are not allowed.

`Upload` permits Query, Begin, Put, Finalize, and Abort; the native host also
checks the persisted transfer owner. `Read` permits Describe and Read, including
the download's EOF check. Missing grants deny access. No bootstrap channel can
use these methods, even if its hello maps to a principal named in a grant. The
seven built-in paths must not appear in either Go route table. Other Go handlers
still require `Permit`. Media-only listeners do not need Go handlers or `Permit`.
`AllowEmptyReturning`, terminal receipts, and gateway recovery cannot be
combined with this media host.

Use a dedicated absolute directory with mode `0700` on a local filesystem, with
trusted parents. Rust owns the SQLite database, sidecars and lock file; do not
replace or share them, or point multiple authorities at the same directory.
The SDK refuses another media listener on that directory while it is owned.
Use separate paths for client checkpoints and exports. Provision disk quotas,
backups and at-rest protection outside the SDK.

The grants are copied at bind, not dynamically reloaded. Change them by joining
`Shutdown`, then reopening the same directory and scope with the new policy.
For enrollment withdrawal, first revoke the enrollment in the Go provider,
then use `CloseGeneration` to fence and join its live sockets. Cancellation
does not prove rollback of an already admitted SQLite commit. The service
uses normal gateway admission; it does not reserve interactive capacity or
enforce per-principal disk quotas. See [the native media contract](https://github.com/tinkle-org/syntra/blob/HEAD/MEDIA.md).

## Client lifecycle and media

`Status()` and `WaitReady(ctx)` report the interactive lane. `LaneStatus(lane)`
snapshots `InteractiveLane` or `MediaLane` without dialing. Lane generations are
independent. `Pause`, `Resume`, `SetNetworkAvailable`, `Wake`, and `Retry` signal
the connection manager; they do not join work, resend calls, or resume transfers.
They can return `ErrPending` during client startup.

For returning TCP, `CallBulk`, `StartUpload`, and `StartDownload` use the
on-demand media lane. An admission error of `ErrPending` (not ready) or
`ErrBusy` (no capacity) starts no RPC or transfer worker. Retry admission under
a deadline; once work is admitted, observe its result instead of resubmitting it.

- **Upload:** Give `StartUpload` an immutable private source file and a
  `MediaManifest` that pins the object, version, transfer ID, length, and SHA-256.
  To resume explicitly, reuse the exact manifest and account so the worker can
  query the host's transfer state.
- **Download:** Give `StartDownload` the exact manifest, a private SQLite
  checkpoint path, a stable `storeScope` for the authority and account, and a
  new private staging path. The worker exports verified bytes without overwriting
  an existing file. Publish the file only after success. A failed export can
  leave a partial file; keep the checkpoint and use a fresh staging path to resume.
- **Completion:** Read `Transfer.Poll()` or `Transfer.Wait(ctx)` and check both the
  local error and `TransferResult.Code` (zero means success). `Progress()` is
  observational, not a durable checkpoint. Canceling `Wait` stops only the wait;
  `Cancel()` requests a local stop, not a remote rollback. After the worker joins,
  `Release()` frees its slot without erasing the checkpoint. Each client can
  retain at most two transfer handles, including unread results.

The peer must serve the
[media RPC contract](https://github.com/tinkle-org/syntra/blob/HEAD/MEDIA.md#transfer-an-immutable-version).
For a Go listener, use the
[native provider media host](#host-media-on-a-provider-gateway).

## Negotiated recovery

**Client:** Use `OpenWithRecovery(ClientConfig, RecoveryConfig)` for one durable
stream on the returning TCP interactive lane. Provision the selector and local
`RecoveryScope` (`PrincipalScope` and `StableStream`) with an existing full
`RecoveryRecord` and a source-issued checkpoint. `RecoveryStore` owns durability:
`Commit` atomically compares the expected position and persists the full record,
accepting an exact duplicate as a no-op. Return `RecoveryCommitUnknown` if a write
may have taken effect. The SDK supplies no recovery database.

`RecoveryApplication.Restore` loads the durable record into the application;
`Apply` computes full replacement state from each batch. The SDK commits it
before confirming the batch. Callbacks are serialized per client; bound their
I/O and keep irreversible effects out of these callbacks. `WaitReady` is not
catch-up: use `RecoveryStatus()` and look for `RecoveryRestored` on the current
interactive generation. Its connection generation is distinct from the provider
stream generation. Reconnect reloads durable state; missing history or uncertain
commit does not authorize resetting the checkpoint or falling back to live-only
or snapshot restore. Do not mix ordinary notifications into a negotiated stream.

**Host:** Use `ListenProviderGatewayWithRecovery(config, source)`. A
`RecoverySource` authorizes operations for the verified `RecoveryCaller`, resolves
the selector to a stable stream at a fixed boundary, reports its current
generation, validates issued checkpoints for that exact principal, stream, and
generation even after restart, and returns contiguous replay pages within the
supplied budget. History and issued-checkpoint evidence are application-owned.
An optional `RecoverySnapshotSource` serves immutable snapshot pages to peers
that request them; `OpenWithRecovery` does not fetch them as a fallback.

Use `Server.PublishRecovery` only after the source can recover and replay the
issued batch. It queues for matching live subscriptions; success proves neither
that a subscriber existed nor that it received the batch. Retrying a
resource-exhausted publish can duplicate delivery; use the identical batch and a
bounded retry budget. Honor source callback deadlines and return only after the
work has stopped.

## WSS for one returning enrollment

Use the same `ClientConfig` and `ServerConfig` as above, with separate TLS inputs:

```go
server, err := syntra.ListenWSS(serverConfig, syntra.WSSServerTLS{
    ServerName: "rpc.example.com", CertificateChainDER: chain, PrivateKeyDER: tlsKey,
})
// On the client, independently provision clientConfig.Address and ServerPin.
client, err := syntra.OpenWSS(clientConfig, syntra.WSSClientTLS{
    ServerName: "rpc.example.com", RootsDER: roots,
})
```

`Address` is the numeric socket endpoint; `ServerName` is an ASCII DNS identity
for TLS and is not resolved to choose a dial target. Provide one or more DER trust
anchors. Rust verifies the certificate chain, DNS name, and validity period against
only those roots. The listener expects that name as SNI and takes a leaf-first DER
chain and a matching PKCS#8 DER TLS key, separate from the Syntra private key.
Roots and chains accept up to 16 entries of at most 64 KiB each. Trust inputs are
immutable for an owner; shut down and reopen to change them. There is no online
certificate revocation checking.

The native driver requires TLS 1.3 and `http/1.1` ALPN before the fixed
`/syntra/1.0/ws` upgrade. It then checks the independent Syntra pin and returning
enrollment. Use `WaitReady`, `Call`, and `Shutdown` as for TCP. Reconnect stays on
the same trusted WSS endpoint; there is no system-root lookup, TLS resumption,
or early data. `OpenWS` and `ListenWS` are an explicit development-only choice:
they require loopback on both ends, still use the Noise pin, and never replace WSS
after a failed attempt. The Go module links the `go-wss` native archive.

## Failures, cancellation, and shutdown

- `Call` returning `ErrPending` or `ErrBusy` means the request was **not
  admitted**. An admitted call can instead return a numeric `RPCError`. A handler
  can return a known code such as `RPCNotFound`; its private error text or panic
  is never sent to the caller.
- Set deadlines on readiness and call contexts. A call with no deadline uses the
  bounded native default. After admission, canceling stops the caller's wait;
  the SDK drains the result and retains the slot until the native call settles.
  Cancellation, deadline expiry, and disconnect do not undo effects, and the SDK
  never replays an admitted call.
- After a successful open or bind, call `Shutdown` with a fresh, bounded context,
  even if readiness or a call failed. Client shutdown stops admission, joins
  outstanding work and recovery callbacks, and discards retained transfer
  results. Server shutdown joins its callbacks. If shutdown times out, cleanup
  continues; keep the owner and call `Shutdown` again to wait. A timeout cannot
  force a stuck callback to exit.

## Shared provider gateway budgets

Create one `NewProviderGatewayBudget(ProviderGatewayBudgetConfig{MaxConnections:
4096, MaxExecutions: 1024})` and pass the **same** `SharedBudget` to each
`ListenProviderGateway` bind in the group. Set `MaxRPCsPerSocket: 16` separately
on each listener. `MaxConnections` on the listener remains a local cap (zero
selects 32; with a shared pool it can be up to 4096). `MaxConnectionsPerIP`
remains listener-local and defaults to the lesser of 16 and the local cap.

The shared socket pool covers handshakes, live sockets, and supervised teardown.
Rust accepts to learn the peer address, then closes excess sockets without
reading handshake bytes or waiting for shared credit. Kernel backlog and the
transient socket being checked at each listener are not pool occupancy. Idle
listeners don't reserve shared slots. The RPC pool covers admitted executions,
including late Go work until it acknowledges stop; socket close and client
cancellation alone don't return execution credit. Exhaustion returns
`ResourceExhausted` on an otherwise live RPC path. Handshake callbacks and
non-RPC work have separate existing limits. Queue capacities count items, not
bytes, and there is no cross-listener scheduling fairness guarantee.

To also share attempt limits, provide `AttemptLimits` and `AttemptIdleTTL` on
the budget, not the listener. The buckets use the accepted numeric TCP peer
IP. A global credit is consumed before checking the per-IP rate or source-table
capacity, even when that check denies the attempt. An existing source observed
after the global check refreshes its idle TTL; it can be reclaimed only once
both that TTL and full refill have elapsed. Without the shared budget, the
original listener-local `AttemptLimits` still charges global credit only on
admission and reclaims at full refill.

Both capacity knobs default off. Either `SharedBudget` or `MaxRPCsPerSocket`
opts out of the legacy 16-active/32-pending listener dispatcher and four-slot
dispatch-peer cap in favor of the runtime's per-socket and aggregate limits.
`Close` on the budget prevents new binds; it neither stops existing listeners
nor resets their accounting. Shut down each listener separately and observe
joined shutdown before assuming its callbacks stopped.

`Server.Wait(ctx)` observes listener exit without initiating shutdown. An
unexpected listener failure returns `ErrInternal`; an orderly stop returns nil.
Use `Shutdown(ctx)` to stop and join the server. Listener exit alone does not
mean that callbacks or application cleanup have joined.

To send reviewed public text alongside an RPC error, return
`NewPublicRPCError(code, text)` directly from a handler or a supported provider
RPC callback. Ordinary and wrapped errors do not disclose their text. Invalid
or oversized public text falls back to the generic message. Never include
private diagnostics or secrets. Go client calls still return numeric RPC errors.

## Test a checkout

Run the commands below from the repository root on a source branch. Edit the Rust
bridge and ABI headers under `rust/bridge/ffi/` and the Go generator under `rust/bridge/go/`,
not the generated files tracked in `go/`. The generator copies this guide from
`rust/bridge/go/README.go.md` to the module's `README.md`.

Check the generated source first (requires `rustc` and `gofmt`), then build the
archive for the container's architecture into `go/internal/ffi/` for local
testing. Do not commit that archive. If you only want to use a published version,
follow [Install](#install) instead; the tagged `go/` already includes both archives.

```sh
python3 scripts/generate-go.py --check

docker run --rm --user "$(id -u):$(id -g)" -e CARGO_HOME=/tmp/cargo \
  -v "$PWD:/src:ro" -v "$PWD/go/internal/ffi:/src/go/internal/ffi" -w /src \
  rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86 \
  bash scripts/package-go-linux.sh

docker run --rm --network none -v "$PWD:/src:ro" -w /src \
  golang:1.23.12-bookworm@sha256:167053a2bb901972bf2c1611f8f52c44d5fe7e762e5cab213708d82c421614db \
  bash scripts/test-go-consumer.sh
```

The [Go SDK workflow](https://github.com/tinkle-org/syntra/blob/HEAD/.github/workflows/go-sdk.yml)
defines the Linux builds, race and cgo checks, offline module and vendor tests,
and Go/Rust interoperability checks.

Run the echo example and the two-peer test fixture from the repository root on
supported Linux after building the matching archive. Neither is an install step:

```sh
CGO_ENABLED=1 go -C rust/bridge/go/tests test -count=1 -run '^Example$' -v .
CGO_ENABLED=1 go -C rust/bridge/go/tests test -count=1 -run '^TestTwoPeers$' -v ./twopeer
```

With the matching archive, run the focused lifecycle checks:

```sh
cargo test --locked -p syntra-ffi --no-default-features --features go-wss --lib provider_gateway_
CGO_ENABLED=1 go -C rust/bridge/go/tests test -race -count=1 -run '^TestProvider(Lifecycle|AuthorizationGroup|OwnedClose)' -v .
```

See [Go module releases](https://github.com/tinkle-org/syntra/blob/HEAD/CONTRIBUTING.md#go-module-releases)
for publication instructions.

### Verification matrix

The Linux `amd64` and `arm64` jobs configure these checks. Each row identifies
what its fixtures exercise, not a pass result for a particular revision or
proof of Go/Rust feature parity.

| Check | Coverage |
| --- | --- |
| [Go provider lifecycle tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/provider_lifecycle_test.go) | Exact proved socket before Ready, disconnect without an RPC, sibling isolation, cleanup after failed authorization, and distinct socket, native-work, and Go-cleanup waits. |
| [Go provider socket tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/provider_socket_test.go) | One socket closes while its handler is still running and a same-generation sibling stays live. Pre-handshake per-IP rejection leaves capacity for another IP, and released peer capacity is reused. |
| [Go route tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/routes_test.go) and [native SDK route tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/ffi/src/sdk_routes_tests.rs) | Direct-route rotation on each returning lane and local allowlist refusal in Go. Authenticated SOCKS5 and CONNECT with nonempty Bootstrap hello, and proxy-auth refusal without direct fallback, at the native bridge. |
| [Go empty-hello tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/empty_hello_test.go) | Bootstrap and Returning via `Address` and explicit `TCPDirect` routes, independent listener opt-ins and default refusal, application denial, and invalid client configurations. These do not test empty hello through a proxy. |
| [Go terminal tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/provider_terminal_test.go) and [wrapper tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/provider_terminal_wrapper_test.go) | Fixed and selected evidence, wrapper payload and scope, ordinary dispatch, fail-closed selection, and retained work after expiry. |
| [Go provider media tests](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/go/tests/provider_media_test.go) | Upload and download on the Go provider host, exact grants and transfer ownership, Bootstrap refusal, ordinary route coexistence, and reopening the store with changed grants. |
| [Go/Rust TCP interop](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/ffi/tests/go_interop.rs) and [mixed gateway fixture](https://github.com/tinkle-org/syntra/blob/HEAD/rust/bridge/ffi/tests/gateway_interop.rs) | Returning echo in both directions, in-memory gateway enrollment, Go media client against a Rust host, Go recovery client against a Rust host (including empty hello direct and over an explicit direct route), and Rust recovery client against a Go provider with nonempty hello. |
| [Go/Rust WS and WSS interop](https://github.com/tinkle-org/syntra/blob/HEAD/rust/net/tests/go_websocket_interop.rs) | Single returning enrollment in both directions on each carrier. |

## Licenses and notices

Keep `LICENSE` and `NOTICE` with redistributions. The offline consumer test
checks both files in the downloaded module and after `go mod vendor`.

To refresh `rust/bridge/go/NOTICE`, use the release builder toolchain with
`rust-src`. The script needs Cargo sources and the pinned LLVM compiler-rt
notices from GitHub. Review the output before packaging.

```sh
export RUSTUP_TOOLCHAIN=1.100.1
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component rust-src
python3 scripts/go-notices.py --write
python3 scripts/go-notices.py --check
```
