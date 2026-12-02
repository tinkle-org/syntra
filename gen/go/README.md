# Syntra Go SDK

Package `syntra` serves and calls RPCs over encrypted TCP for already-enrolled
peers. Go handlers receive and return opaque `[]byte` payloads. Rust owns the
connection, encryption, and Protobuf wire format; the Go module ships no `.proto`
files or generated Go Protobuf bindings and needs no `protoc` or Go Protobuf runtime.

## Install

Select a published `go/v…` tag from [Syntra releases](https://github.com/tinkle-org/syntra/releases).
If none is available yet, use the [source checkout instructions](#test-a-checkout).
From your application's Go module, replace `vX.Y.Z` with the published version,
including any `-rc.N` suffix:

```sh
go get github.com/tinkle-org/syntra/go@vX.Y.Z
```

Import `"github.com/tinkle-org/syntra/go"` and refer to it as `syntra`. The
release packaging commit copies the generated source from `gen/go/` to the
repository-root `go/` and adds both native static archives and their provenance.
Because the published module has its `go.mod` in `go/`, the Git tag for `@vX.Y.Z`
remains `go/vX.Y.Z`. Go fetches the headers and archives from that tagged tree,
not from GitHub Release attachments.

See Go's [publishing guide](https://go.dev/doc/modules/publishing) and
[mapping versions to commits](https://go.dev/ref/mod#vcs-version).

- **Targets:** Linux `amd64` and `arm64` with glibc 2.36 or later. musl, macOS,
  and Windows are not supported Go targets.
- **Build tools:** Go 1.23 or later, `CGO_ENABLED=1`, and a C compiler/linker
  for the target (`CC`, e.g. `gcc`). A packaged tag needs neither Rust nor Cargo.
  There is no pure-Go fallback.
- **Private access:** If the repository is private, configure Git credentials
  with read access and include `github.com/tinkle-org/syntra` in `GOPRIVATE`
  before fetching. With Go's default settings this bypasses the public proxy
  and checksum database for this repository; it does not grant access.

## Provision and call

Provision **one returning identity per listener** over a trusted channel before
connecting. There is no anonymous mode, first-contact bootstrap, trust on first
use, or fallback to another pin, identity, or carrier.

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

The runnable [echo example](https://github.com/tinkle-org/syntra/blob/main/crates/syntra-ffi/tests/go-consumer/example_test.go) generates disposable credentials,
registers one `syntra.Handler`, and calls it on loopback. Read the listener's
bound address with `Server.Addr()`. `Open` starts the client without waiting for
authentication. Use `Client.WaitReady(ctx)` before `Client.Call(ctx, method,
payload)`; `Client.Status()` is a snapshot, not a guarantee for a later call.

### Failures, cancellation, and shutdown

- `Call` returning `ErrPending` or `ErrBusy` means the request was **not
  admitted**. An admitted call can instead return a numeric `RPCError`. A handler
  can return a known code such as `RPCNotFound`; its private error text or panic
  is never sent to the caller.
- Set deadlines on readiness and call contexts. A call with no deadline uses the
  bounded native default. After admission, canceling stops the caller's wait;
  the SDK drains the result and retains the slot until the native call settles.
  Cancellation, deadline expiry, and disconnect do not undo effects, and the SDK
  never replays an admitted call.
- After each successful `Open` or `Listen`, call `Shutdown` with a fresh, bounded
  context, even if readiness or a call failed. Client shutdown stops admission
  and joins outstanding calls. If `Shutdown` times out, cleanup continues: keep
  the client or server and call `Shutdown` again to wait.
- At most 16 Go handlers run at once per listener. Server shutdown cancels their
  contexts; handlers must observe cancellation and return. A shutdown timeout
  cannot force a stuck handler to exit.

## Test a checkout

Run the commands below from the repository root on a source branch. Edit the Rust
bridge, ABI headers, and Go binding generator under `crates/syntra-ffi/`, not the
generated files tracked in `gen/go/`. This guide is copied from
`crates/syntra-ffi/bindgen/README.go.md` to the module's `README.md`.

Check the generated source first (requires `rustc` and `gofmt`), then build the
archive for the container's architecture into `gen/go/internal/ffi/` for local
testing. Do not commit that archive. If you only want to use a published version,
follow [Install](#install) instead; the tagged `go/` already includes both archives.

```sh
python3 scripts/generate-go.py --check

docker run --rm --user "$(id -u):$(id -g)" -e CARGO_HOME=/tmp/cargo \
  -v "$PWD:/src:ro" -v "$PWD/gen/go/internal/ffi:/src/gen/go/internal/ffi" -w /src \
  rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86 \
  bash scripts/package-go-linux.sh

docker run --rm --network none -v "$PWD:/src:ro" -w /src \
  golang:1.23.12-bookworm@sha256:167053a2bb901972bf2c1611f8f52c44d5fe7e762e5cab213708d82c421614db \
  bash scripts/test-go-consumer.sh
```

The [Go SDK workflow](https://github.com/tinkle-org/syntra/blob/main/.github/workflows/go-sdk.yml)
runs on both architectures. The consumer script runs the external public API tests
with `go test -race` and `GOEXPERIMENT=cgocheck2`, then links and runs a consumer
from a local module proxy and from `vendor/` without Rust. The workflow also
exercises both Go client/Rust listener and Rust client/Go listener round trips.

For just the echo example on supported Linux after building the local archive:

```sh
CGO_ENABLED=1 go -C crates/syntra-ffi/tests/go-consumer test -count=1 -run '^Example$' -v .
```

See [Go module releases](https://github.com/tinkle-org/syntra/blob/main/CONTRIBUTING.md#go-module-releases) for publication
and retry rules.

## Licenses and notices

The module ships `LICENSE`, a regular copy of the repository's Apache license,
and `NOTICE` for the native archives. Keep both files with
redistributions. The offline consumer test compares both files byte-for-byte
in the downloaded module and after `go mod vendor`.

Maintainers: regenerate the reviewed `crates/syntra-ffi/bindgen/NOTICE` from the repository root. This
requires Python 3, the pinned Rust toolchain with `rust-src`, Cargo sources,
and access to the pinned LLVM compiler-rt license and credits on GitHub.

```sh
export RUSTUP_TOOLCHAIN=1.100.1  # Go release builder, not the workspace MSRV
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component rust-src
python3 scripts/go-notices.py --write
python3 scripts/go-notices.py --check
python3 scripts/generate-go.py --write  # Refresh gen/go/ after reviewing NOTICE.
```

The generator reads the locked `syntra-ffi/go-tcp` normal and build graphs for
both Linux GNU targets, including proc macros but not dev-dependencies. It
collects upstream license files, acknowledgements and reviewed embedded notices
(including the SQLite amalgamation), plus the pinned Rust standard library,
its locked dependencies and compiler runtime. When dependencies, features,
targets or the toolchain change, review new sources for bundled code and
update the generator as needed. File discovery is not a per-source license audit.
