# Contributing to Syntra

Run commands from the repository root. **Rust 1.89.0 is the toolchain**;
the crate MSRV floor of **1.89** is an API/build compatibility constraint,
not a secure-runtime recommendation. Production binaries must be built with
a security-patched toolchain. Current dependency versions include
`snow =0.10.3`, `getrandom 0.4` in core, `tokio 1`, `tungstenite`/`tokio-tungstenite`
0.30 and `rustls 0.23`. Keep dependency versions and checksums consistent
unless updating them is part of the change.

Read [CONNECTION.md](CONNECTION.md) for Syntra 1.0 encryption and connection
guidance. Review protocol changes in this repository; see
[schema and generated code](#schema-and-generated-code).
The implementation remains experimental despite RC publication; formal conformance has
not been executed and independent security review remains outstanding.

`syntra-net` has an empty default feature set: the native carrier-neutral
record driver is available without socket dependencies. `tcp` supplies TCP I/O;
`websocket` supplies framing/upgrade, loopback WS and the trusted application TLS
provider boundary without a production TLS implementation dependency. `tls-rustls`
adds optional rustls WSS convenience APIs. `reconnect` supplies reconnection;
`managed` enables TCP/reconnect and owns runtime/client/listener lifecycle.
Add `websocket` for managed loopback WS and application-provider WSS listeners.
The TCP-gated `routes` module composes explicit allowlisted endpoints with fresh
per-attempt inputs. `proxy` enables TCP with SOCKS5/HTTP CONNECT, forward metadata
helpers and proxied TCP/WSS routes.
`http` independently enables candidate HTTP/HTTPS connections with
Noise, hello/ready and RPC, a bounded listener/association registry and raw
codec/pair APIs. It enables `syntra-core/http-candidate`, `getrandom` and the
application TLS boundary without implying `websocket` or a TLS implementation.
With `managed,http`, `Network::listen_http`/`listen_https` own the inline listener
run; routes support direct, SOCKS5/CONNECT and real plain-HTTP forward paths.
These carriers are experimental; test the full connection separately from its raw codec.
`native-enrollment` is explicitly opt-in. See the [feature table](README.md#workspace-and-scope).

Keep the ownership boundaries: `syntra-core` owns framing and record protection
through `syntra_core::secure_channel`, `syntra-runtime` owns sessions, and
`syntra-net` owns native I/O. Core and runtime remain portable to WASM, with
platform I/O supplied by the embedder. `syntra-ffi` owns the native ABI and
`syntra-integration` supplies the Docker fixture peer. FFI features require their
own checks.

## Checks

SDK-owned tests and tooling must run without another SDK checkout, toolchain or
release. Keep developer experiments and their evidence in a developer-local cache
outside this repository and its public documentation.

```sh
export RUSTUP_TOOLCHAIN=1.89.0
cargo fmt --all -- --check
cargo test --locked
cargo test --locked --workspace
cargo test --locked -p syntra-runtime --no-default-features --features file-store
cargo test --locked -p syntra-net --no-default-features
cargo test --locked -p syntra-net --no-default-features --features tcp
cargo test --locked -p syntra-net --no-default-features --features http
cargo test --locked -p syntra-net --no-default-features --features managed,http,proxy --test http_connections --test network_http --test routes
cargo test --locked -p syntra-net --no-default-features --features managed,http,websocket,proxy --test http_connections --test network_http --test routes
cargo test --locked -p syntra-core --no-default-features --test http_candidate_context
cargo test --locked -p syntra-core --no-default-features --features http-candidate --test http_candidate_context
cargo test --locked -p syntra-net --no-default-features --features websocket
cargo test --locked -p syntra-net --no-default-features --features tls-rustls --test wss
cargo test --locked -p syntra-net --no-default-features --features tcp,tls-rustls,reconnect
cargo test --locked -p syntra-net --no-default-features --features managed
cargo test --locked -p syntra-net --no-default-features --features managed,websocket,proxy --test network_websocket --test routes
cargo test --locked -p syntra-net --no-default-features --features managed,tls-rustls,proxy --test network_websocket --test routes
cargo test --locked -p syntra-net --no-default-features --features proxy
cargo test --locked -p syntra-net --no-default-features --features tls-rustls,native-enrollment
cargo bench --locked -p syntra-net --no-default-features --features tcp --bench pipe -- --test
python3 scripts/cargo_contracts.py isolation
python3 scripts/cargo_contracts.py websocket
python3 scripts/cargo_contracts.py managed-websocket
python3 scripts/cargo_contracts.py http
python3 -B -m unittest discover -s scripts/tests -p 'test_*.py' -v
cargo clippy --locked --workspace --all-targets -- --no-deps
cargo test --locked -p syntra-ffi --no-default-features --features production
cargo test --locked -p syntra-ffi --no-default-features --features test-fixture
python3 rust/bridge/ffi/tests/build_contract.py
cargo check --locked -p syntra-core -p syntra-runtime --target wasm32-unknown-unknown
cargo check --locked -p syntra-core --no-default-features --features http-candidate --lib --target wasm32-unknown-unknown
python3 rust/net/tests/target_contract.py
sh rust/core/tests/run-kernel-browser.sh
git diff --check
```

Root builds/tests without package selectors or `--workspace` use
the four `default-members` (`syntra-core`, `syntra-runtime`, `syntra-net`,
`syntra-ffi`). The five-member workspace additionally includes
`syntra-integration`; `--workspace` unifies its `tcp` and `websocket` features into
`syntra-net`.
Keep the isolated default and explicit carrier/reconnect invocations separate;
workspace success alone does not establish socket-free default isolation.
The isolation lane checks normal/build dependency graphs on host and WASM targets.
The websocket lane selects only `websocket`; managed-websocket checks the
managed/WebSocket/proxy composition and its TCP/reconnect requirements. Both
reject production TLS dependencies and unification of `syntra-net/http` or
`syntra-core/http-candidate`; defaults reject these features too. The http lane
requires both HTTP feature gates, checking standalone, managed/proxy and mixed
WebSocket compositions. It rejects TLS implementations and state stores, and
rejects WebSocket dependencies in the non-WebSocket graphs. Dev dependencies
supplying test certificates/TLS peers are excluded from all graph checks.
The target contract compiles each native feature independently, checks native
WASM rejection and portable core candidate compilation, and requires nonzero
passing tests in `http_records`, `http_connections`, `network_http`, HTTP unit
tests, `tls_provider`, `wss`, `recovery_wss`, `network` and `proxy`.
It also runs `network_websocket` and `routes` with both `managed,websocket,proxy`
and `managed,tls-rustls,proxy`. Provider WSS is exercised in both; the first has
no production TLS implementation dependency. Convenience WSS selectors need
`tls-rustls`; recovery WSS also needs `reconnect`. Compilation or a zero-test
result is not execution. Candidate HTTP connection/listener/routes run separately
with `managed,http,proxy` and `managed,http,websocket,proxy`; three exact proxy/
forward regressions require the named single-test execution proof in both modes.
Core `http_candidate_context` runs without the feature to prove rejection and
with it to check the fixture hash, golden contexts and full Noise prologue.
Raw codec/record tests alone remain lower-level evidence; full-RPC tests are
implementation evidence, not independent interoperability or security review.
Low-level native driver APIs require Tokio; managed networking owns its runtime.
WASM embedders compose core/runtime with
platform I/O.
The net crate's native features must be disabled on WASM.

Install the `wasm32-unknown-unknown` target for this toolchain first. The
FFI contract also requires Python 3, `nm` and a C compiler. The kernel browser
runner requires `wasm-bindgen-test-runner` matching Cargo.lock and a browser/WebDriver;
set `NO_HEADLESS=1` for an interactive browser. It exercises kernel tests, not a
carrier. Run the relevant focused tests while iterating. The container suite is ignored by workspace
runs; follow its own tooling instructions and record the actual fixture revision.
A container round trip covers SDK-local connectivity, not formal conformance.

Security checks:

```sh
cargo install --locked cargo-deny --version 0.20.2
cargo install --locked cargo-audit --version 0.22.2
cargo deny --locked check advisories licenses sources
cargo audit --deny warnings
```

`cargo deny` gates licenses, advisories and sources; `cargo audit` gates
RustSec advisories. Recheck when dependencies or reachable code paths
change; dependency presence and code reachability are different scan
findings. See [the security policy](.github/SECURITY.md) for private vulnerability reports.

Fuzz and negative tests:

The isolated [parser checks](rust/core/fuzz/README.md) use cargo-fuzz with AddressSanitizer.
The frame target compares structurally admitted raw requests and generated legal
requests with Prost. PRs and `main` cap inputs at 4 KiB and run for 60 seconds
per target. Scheduled runs use 900 seconds per target; `--large-frame` raises
only the frame input cap to 1 MiB + 1 byte. See the
[failure replay instructions](rust/core/fuzz/README.md#retain-and-replay-a-failure)
for the one-day synthetic artifact and local `--failure-dir` usage. CI also checks
both parser workspace locks (`rust/core/fuzz/Cargo.lock` and
`rust/runtime/fuzz/Cargo.lock`) against RustSec and the workspace dependency policy.

For request decoder changes, run `cargo test --locked -p syntra-core --test phase2_wire`
for deterministic parity, varint, and envelope-size cases. Run `codec_vectors`,
`encode_allocation`, `runtime_defects`, and pump split-point and fault-injection
tests when touching their parsers. Keep fixture inputs and expected bytes together
in review; distinguish local parser checks from carrier integration tests.

The exact context/prologue fixture tests cover **public encoding only**, not
independent Noise cryptographic vectors. The separate [resolver known-answer tests](rust/core/tests/fixtures/resolver_kats/README.md)
check published primitive and Noise suite vectors through Syntra's Snow resolver;
they do not exercise Syntra's wrapped flights or assert interoperability with another SDK.
Record the source revision and scope of each result. Same-library round trips
and generated-byte checks do not establish formal conformance, device validation or independent
security review.

Workflows (all actions SHA-pinned, `contents: read`, timeouts, concurrency
cancel for PRs):

- `CI` – PR/main validation (`clippy`, `rust`, `generated-rust`,
  `manifest-cases`, `package`, `security`, `actionlint`, `dependency-review`,
  aggregator `required`), including full native compatibility tests on macOS and
  Windows. PR/main CI and scheduled validation call the same Windows workflow.
  `fmt` is informational. Require `required` in the main-branch ruleset.
- `Scheduled` – periodic Linux/macOS/Windows validation rechecks, coverage and
  vulnerability scans (does not gate PR/main validation).
- `Integration` – separate Docker-based connectivity checks; see
  [the integration guide](rust/integration/README.md).
- `Benchmarks` – same-runner Criterion comparisons for source and Cargo build-input changes on `main`,
  covering frame round trips and protected records; see [BENCHMARKS.md](BENCHMARKS.md).
- `CodeQL` – Rust and Actions analysis. After the initial scan, administrators
  should require CodeQL results on `main` with security severity **High or higher**.
  An uploaded scan alone does not block findings. Enable repository secret scanning
  and push protection in GitHub settings; never allowlist a whole fixture directory.
- `Release` – one release-plz PR and gated publication for the Rust crates and
  Go module. See [reports and releases](#reports-and-releases).
- `Go SDK` – Linux native builds and consumer checks, reused by `Release` for
  validation. It does not publish.

Dependabot updates `cargo` and `github-actions` weekly; update SHAs via
Dependabot PRs after review, never floating tags.

Use neutral opaque payloads and local test fixtures. For behavior changes,
include a focused regression that asserts observable behavior. Report existing
test failures separately rather than changing semantics to make unrelated
checks pass. Describe which checks you exercised in your pull request.

For channel changes, preserve fresh RNG use, exact context bytes, carrier
binding, record ordering, bounds, cancellation and abortive close ownership.
Exercise fragmented prefixes/messages, partial I/O, invalid tags, stalled
writes and revocation as appropriate. Keep host callbacks nonblocking and
verify policy before handler effects. Exercise `Listener` admission through
the ready write and owned shutdown when changing orchestration. Writer tests
must preserve FIFO snapshot ownership, admission accounting, loop progress
during stalls, bounded terminal drains and cancellation/join behavior. Validate
enrollment, recovery, rotation and lifecycle changes at their actual integration
boundaries; a primitive/helper regression alone does not prove the complete
flow. Snow and runtime secret-erasure limits must remain explicit until
evidence changes.

Custom initiator writers must preserve the byte-pump's original `Vec<u8>`
allocation and pass it once to `Initiator::prepare_outbound` immediately before
synchronous carrier handoff/encryption. Skip `None`; after `Some`, finish that
unit in order or abort. Never re-gate fragments or ciphertext. Check the source
doc comment and [CONNECTION.md](CONNECTION.md) when changing a writer;
the gate is part of the byte-pump emission contract.

For reconnect changes, preserve single-dial ownership, cancellation-safe inline
establishment, complete ready-batch ingestion and existing partial-frame deadlines.
Status snapshots must stay owned, not borrowed watch guards; generation-fenced
calls must never migrate/replay into a successor. Exercise explicit controls,
elapsed outage budgets through pauses, terminal blocking and retained cleanup
ownership on close timeout. Automated source reviews do not replace
independent human review. Record remaining protocol/host-policy, durable recovery
and FFI/mobile work with the source revision and evidence scope in implementation
issues. Scope each verification claim to the code and boundary exercised.

Repository implementation licensing is Apache-2.0 ([LICENSE](LICENSE) and the root
manifest). Preserve source provenance when updating schemas and fixtures.

## Input provenance and authority

The `.proto` files in [`proto/syntra/v1`](proto/syntra/v1) restore this
repository's `syntra.v1` schema from `b99f56b`, before the Bebop change in
[#54](https://github.com/tinkle-org/syntra/pull/54), with local corrections
to the schema comments. The checked-in schema is the input for this
implementation. That revision identifies the schema's
history; it does not import an external protocol pin, test suite, or verdict.
Both encodings use Core wire version 1. Upgrade peers together; changing
carrier or negotiating recovery does not select a codec.

## Schema and generated code

[`envelope.proto`](proto/syntra/v1/envelope.proto) defines `Frame`;
[`rpc.proto`](proto/syntra/v1/rpc.proto) defines the RPC messages;
[`recovery_profile.proto`](proto/syntra/v1/recovery_profile.proto) defines the
negotiated service payloads. Preserve field numbers, reserved names and
numbers, and `oneof` membership. These determine which values a peer can
interpret, independently of Rust naming.

[`buf.yaml`](buf.yaml) defines a module rooted at `proto`; its schema imports
resolve locally. Use **Buf CLI 1.59.0** with [`buf.gen.yaml`](buf.gen.yaml),
which pins `buf.build/community/neoeinstein-prost:v0.4.0`, **revision 1**.
The Cargo runtime dependency is `prost = "=0.14.6"`. Normal builds
read [`syntra.v1.rs`](rust/core/src/generated/syntra.v1.rs) directly.
Do not hand-edit it. From the repository root, with `buf` on `PATH` and access
to `buf.build` for remote generation:

```sh
python3 scripts/check-generated.py --write  # Regenerate after editing a schema.
python3 scripts/check-generated.py          # Check for drift without changing the checkout.
```

Use the script rather than bare `buf generate`: it runs the pinned plugin in
a temporary directory and adds `#[prost(skip_debug)]` to `ClientHello` so its
credential is not included by a generated `Debug` implementation. The drift
check compares filenames and bytes after that step.

Use the public `syntra_core::proto` types. The crate root also re-exports
`Frame`, `RpcRequest`, and `RpcResult`. For example, this is a successful
empty RPC result; omitting `outcome` is invalid:

```rust
use syntra_core::proto::{frame::Body, rpc_result::Outcome, RpcResult};

let body = Body::Result(RpcResult { outcome: Some(Outcome::Payload(vec![])) });
```

Use `Body::Request(RpcRequest { .. })` for a request. Recovery uses names such
as `RecoverySubscribeRequest` and `RecoverySubscribeResponse`. In a wire error,
`proto::RpcError.code` is a raw `i32`; zero (`ErrorCode::Unspecified`) is invalid.

Use `syntra_core::encode_frame` and `syntra_core::decode_frame` at the frame
boundary. A generated type does not enforce raw-wire or connection-state
rules. Review the schema, generated bindings, validation, and local fixtures
together: compare expected bytes as well as decoded values, since a round
trip alone can pass when both sides change. See [records and carriers](CONNECTION.md#records-and-carriers)
for framing outside Protobuf.

## Implementation evidence

Use this checkout's [protocol contract](protocol-contract.json) and fixtures.
With the Python dependencies from `scripts/requirements-evidence.txt` installed,
run `python3 scripts/conformance_evidence.py` to check those inputs. This
default invocation is not a peer run or a formal conformance assessment.
Record the local revision, feature set, command, and named cases that actually
ran. Distinguish a generated-file comparison from a codec fixture and from an
encrypted round trip with this SDK on both ends. A zero-test filter or successful
compilation is not an executed test. Report performance only from measurements
with the setup and timing boundary described in [BENCHMARKS.md](BENCHMARKS.md).

## Reports and releases

Open issues and pull requests in [`tinkle-org/syntra`](https://github.com/tinkle-org/syntra).
The [Release workflow](.github/workflows/release.yml)
uses the existing release-plz bot and release PR for both the Rust crates and
the [Go module](#go-module-releases). The only release version comes from
`[workspace.package].version` in [`Cargo.toml`](Cargo.toml). There is no separate
Go Release Please PR or `go-sdk-source-vX.Y.Z` tag, and no new publishers.

### Prepare and review the release PR

Make implementation and workflow changes on feature branches, never by pushing
directly to `main`. Require CI and Integration to pass on the current PR revision
before squash-merging, including on the generated release PR.

On pushes to canonical `main`, release-plz uses changes to packaged crates to
open or update the release PR and manage crate changelogs. Do not assume changes
only to Go files will trigger a PR. Batch Go-only work with the next packaged
crate change, or include an appropriate documentation update in the packaged
`syntra-ffi` docs when the change affects Go consumers.

The PR job refreshes and verifies both standalone parser workspace lockfiles
against the local crate versions. If either changes, the job writes both in
one signed bot commit; release-plz itself updates only the root lockfile. Review
the shared version, dependency versions, lockfiles, and changelogs, including
reported API breaks. The Go module path accepts canonical v0/v1 SemVer, including
prereleases, without build metadata.

Keep the `-rc.N` suffix until a stable release is intended. The existing workspace
version, `1.0.0-rc.8`, cannot be republished: the public Go proxy still serves the
old module contents even if a Git tag is absent. The next intended shared version
is `1.0.0-rc.9`, not `1.0.0-rc.1`.

Keep the same-repository `release-plz-*` PR from `github-actions[bot]` up to date.
A human with repository write or admin permission must give effective pre-merge
approval **of the final signed bot tip**. Approving an Actions run does not
count as PR approval. If the built-in token did not trigger checks, close and
reopen the PR as a maintainer; approve any generated workflow runs after reviewing
the diff.

Use GitHub's signed squash merge, retaining ` (#PR-number)` at the end of the
subject. The squash must have the exact reviewed tree and be on `main`'s
first-parent history. Publication starts only from that squash's push to
`tinkle-org/syntra` `main` or a verified retry of the same SHA. Ordinary pushes
run validation but do not publish. Serialize release-PR updates only; a
workflow-wide concurrency group can replace a queued release merge run.

### Validate and publish

Both Rust and Go validation must pass before either publisher runs.

1. **Validate the Rust source.** Run the locked default and workspace tests,
   explicit feature and dependency isolation checks, FFI and WASM contracts,
   production ABI export checks, generated-source and protocol-fixture checks,
   and dependency security checks on the verified squash. Rust validation uses
   1.89.0; release-plz tooling uses stable Rust. Prepublication crate validation
   uses `cargo package --locked -p <crate> --list` to check contents without
   generating archive lockfiles that require the new dependencies on crates.io.
   This does not prove packaged compilation.
2. **Test the Go package before publication.** The [Go SDK workflow](.github/workflows/go-sdk.yml)
   checks generation, notices, native builds, race and cgo checks, offline
   module and vendor builds, and Rust/Go interoperability. The
   [packager](scripts/go_release.py) checks the tested Linux `amd64` and `arm64`
   artifacts against the run's digests and the module headers against
   `rust/bridge/ffi/include/`. The reproducible packaging child adds only those
   archives and `release-provenance.json` under `go/internal/ffi/`. Both native
   runners must resolve the same child through local Git and pass acceptance
   tests against its downloaded and vendored module. This does not test public
   Go proxy propagation.
3. **Publish crates and their compatibility tags first.** Release-plz publishes
   eligible crates in dependency order (`syntra-core`, `syntra-runtime`,
   `syntra-net`, then `syntra-ffi`) and keeps their immutable
   `syntra-<crate>-vX.Y.Z` tags on the source squash. The public set comes from
   package metadata; `syntra-integration` remains `publish = false`. Keep
   `release_always = false` in [`release-plz.toml`](release-plz.toml). Cargo
   publish uses default features on a clean tree with verification enabled:
   no `--allow-dirty`, `--no-verify`, or `--all-features`. The `syntra-ffi`
   crate's default build exports no C ABI; publication does not enable
   `production` or `test-fixture`.
4. **Publish the Go tag and the source release.** After verifying all four
   crates are available and their tags point at the signed squash, the workflow
   pushes `go/vX.Y.Z` on the tested packaging child off `main` and `vX.Y.Z` on the
   squash. It then creates one GitHub Release on the source tag, marked as a
   prerelease for RCs. The Go install resolves `go/vX.Y.Z`, not the source tag.

### Credentials and rulesets

Release jobs use only GitHub's built-in `GITHUB_TOKEN` for GitHub access.
`RELEASE_PLZ_TOKEN` must never exist as a repository, organization, or environment
secret available to this repository, and must never be referenced as a credential
in its workflows. Do not add a PAT to bypass generated-PR workflow approval.
`CARGO_REGISTRY_TOKEN` is a separate crates.io API token exposed only to the gated
Cargo publication step, never to PR preparation, validation, or Go publication.
See the [Release-plz token guidance](https://release-plz.dev/docs/github/token).

Keep the `main` branch ruleset and protect the `v*`, `go/v*`, and
`syntra-*-v*` tag namespaces: restrict creation to authorized release automation
and forbid updates and deletion. These protections require GitHub repository
configuration. The `crates-io-publish` Actions environment must retain its
required reviewers and deployment branch restrictions; a workflow reference
alone does not configure them.

Use an authorized crates.io token scoped to updates for core, runtime, net,
and FFI. Keep its lifetime short and rotate it before expiry. No OIDC permission
or trusted-publisher configuration is required. Never log the token or put it
in a command, file, PR, or commit. See the
[Release-plz quickstart](https://release-plz.dev/docs/github/quickstart) and
[release command](https://release-plz.dev/docs/usage/release).

### Verify and retry

Monitor `Release` for the squash SHA and verify each crate version, all tag
targets, the Go provenance, and the canonical GitHub Release. Check that a fresh
consumer can fetch the module at the shared version. Publication is not atomic
across crates.io, GitHub, and the public Go proxy.

After partial success, inspect what actually landed before retrying: an already
published crate can be skipped without its missing tag being repaired
automatically. If the Go tag already exists, retries must reproduce the tagged
child, including the builder provenance. Prefer rerunning the original failed
job rather than changing the builder in a retry. Stop on conflicting bytes,
provenance, tag targets, or Release metadata. Never move existing tags, create
tags or Releases by hand, or try to overwrite a published version.

For a transient failure, resolve the cause and rerun the failed merge run if its
artifacts are still available. A rerun uses the original source and workflow.
Otherwise, or after a reviewed workflow-only fix, dispatch **Release** on `main`
with `release_commit` set to the full lowercase 40-character SHA of the original,
approved release-PR squash, not the bot tip, packaging child, or latest `main`.
The retry repeats the source and approval checks and validates the same revision
with the current workflow; it does not prepare another release PR. The target
must contain the Protobuf schema, Buf configuration, local generation and
evidence scripts, and Go build inputs needed by validation. For an implementation
fix, prepare a new release PR, accounting for versions already published.

Run the release regression suite from the repository root:

```sh
python3 -B -m unittest discover -s scripts/tests -p 'test_*release*.py'
```

### Go module releases

Edit the [Rust bridge](rust/bridge/ffi/src/) for native behavior and the
[C headers](rust/bridge/ffi/include/) for the ABI. Handwritten `.go` files live
directly in [`rust/bridge/go/`](rust/bridge/go/) and are copied byte-for-byte to
the public [`go/`](go/) module. The ABI glue (`syntra_gen.go`) and Go callbacks
header (`internal/ffi/syntra_go_callbacks.h`) are still generated.

The generator copies the [Go guide](rust/bridge/go/README.go.md) as the module README,
along with the root `LICENSE` and the reviewed `rust/bridge/go/NOTICE`.
For notice changes, use the pinned builder toolchain and `python3 scripts/go-notices.py --write` first.

Never edit the public `go/` module directly or commit native archives there.
Run from the repository root before building archives:

```sh
python3 scripts/generate-go.py --write  # Refresh go/ from the source inputs.
python3 scripts/generate-go.py --check  # Compare filenames and bytes against fresh output.
```

The [checkout instructions](rust/bridge/go/README.go.md#test-a-checkout) cover building
the matching native archive. Go consumer tests stay in [`rust/bridge/go/tests/`](rust/bridge/go/tests/),
along with the echo example, standalone two-peer gateway, and interop fixtures.
None of these ship in `go/`. Qualify each affected path against the exact
revision. A local replacement or a same-SDK round trip does not test a published
module, an older peer, or a consuming application's authorization and recovery policy.

For publication, follow [validate and publish](#validate-and-publish). For
installation from the published module, use the [README command](README.md#syntra).
