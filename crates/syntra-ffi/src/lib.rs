//! Syntra 1.0 native bindings.
//!
//! Default builds export neither the Syntra C ABI nor UniFFI scaffolding.
//! - `test-fixture`: blocking loopback ABI for native tests only.
//!   `syntra_open` always creates an in-process echo/get-put fixture.
//! - `production`: shared-runtime initiator/host and typed recovery client. The
//!   low-level plaintext Core frame adapter implements no cryptographic record
//!   protection and does not establish a canonical connection or an end-to-end
//!   secure session. The embedding application's protected-I/O driver owns
//!   Syntra encrypted establishment, record protection, carrier framing,
//!   transport security, peer verification and ordered I/O.
//!   The application owns authentication policy, authorization policy, method
//!   effects and actual durable persistence.
//! - `managed-media`: additional protected managed client owner and lane/transfer
//!   operations (`include/syntra_managed.h`). Includes the production ABI.
//! - `uniffi`: protected TCP client and host bindings (`syntra_ffi` metadata and
//!   library name). May coexist with `production`, but not `test-fixture`.
//!   Terminal receipts are opt-in for configured Returning methods via
//!   `listen_tcp_with_request_policy`; `listen_tcp` does not enable them.
//!   The C frame-pump ABI is unchanged, and UniFFI does not expose recovery.
//!
//! All WASM targets are rejected at compile time. The production ABI is
//! native-only; no browser ABI is defined here.
//!
//! Native test commands:
//! `cargo test -p syntra-ffi --features test-fixture`.
//! `cargo test -p syntra-ffi --features production`.
//! `cargo test --locked -p syntra-ffi --features uniffi`.
//! Headers: `include/syntra.h` (fixture), `include/syntra_production.h`
//! (production). Checks:
//! `python3 crates/syntra-ffi/tests/build_contract.py`.
//!
//! Authentication, authorization, method schemas, domain behavior, replay
//! storage, presence, and durable data remain host-owned. The plaintext frame
//! boundary is not an unencrypted Syntra mode. WSS additionally requires verified
//! TLS supplied by the application driver; TLS does not replace Syntra encryption.
//!
//! # Caller obligations (fixture only)
//! All non-null pointers must be valid, aligned, and live for the call; input
//! strings must be NUL-terminated; byte buffers must cover their stated
//! lengths. Outputs must be writable and must not overlap one another or any
//! input. Owned return buffers must be freed exactly once with the matching
//! free function and their original length. Unwinding-panic containment does
//! not make invalid pointers, allocation failure, or panic=abort safe.
//! Blocking functions must not be called from a Tokio asynchronous execution
//! context.

#[cfg(target_family = "wasm")]
compile_error!("syntra-ffi does not support WASM: native ABIs only; no browser ABI is available");

#[cfg(all(feature = "production", feature = "test-fixture"))]
compile_error!(
    "production and test-fixture are mutually exclusive ABI modes; never ship the fixture"
);

#[cfg(all(feature = "uniffi", feature = "test-fixture"))]
compile_error!("uniffi and test-fixture are mutually exclusive ABI modes; never ship the fixture");

#[cfg(all(feature = "uniffi", not(target_family = "wasm")))]
uniffi::setup_scaffolding!();

#[cfg(all(feature = "uniffi", not(target_family = "wasm")))]
mod uniffi_api;

#[cfg(all(feature = "test-fixture", not(target_family = "wasm")))]
mod fixture;

#[cfg(all(feature = "test-fixture", not(target_family = "wasm")))]
pub use fixture::*;

#[cfg(all(feature = "production", not(target_family = "wasm")))]
mod production;

#[cfg(all(feature = "production", not(target_family = "wasm")))]
pub use production::*;
