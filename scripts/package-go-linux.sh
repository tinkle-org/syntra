#!/usr/bin/env bash
# Run at the workspace root in the pinned builder (see go-sdk.yml).
set -euo pipefail

arch=$(dpkg --print-architecture)
case "$arch" in amd64|arm64) ;; *) echo "Unsupported Debian architecture: $arch" >&2; exit 1 ;; esac
test "$(getconf GNU_LIBC_VERSION)" = 'glibc 2.36'

dest=gen/go/internal/ffi
# Never repair the generated SDK while testing it.
for header in syntra_{go,managed,production,recovery}.h; do
    cmp "crates/syntra-ffi/include/$header" "$dest/$header"
done

# The distributed staticlib uses the patched compiler, not the workspace MSRV.
export RUSTUP_TOOLCHAIN=1.100.1
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/tmp/syntra-go-target}
cargo build --locked --release --lib -p syntra-ffi --no-default-features --features go-tcp

name=libsyntra_linux_${arch}.a
out="$CARGO_TARGET_DIR/release/$name"
strip --strip-debug --enable-deterministic-archives -o "$out" "$CARGO_TARGET_DIR/release/libsyntra_ffi.a"
# Below GitHub's single-blob limit; two such archives leave ample room in a 500 MiB Go module.
if (( $(stat -c %s "$out") >= 100 * 1024 * 1024 )); then
    echo "$name exceeds the 100 MiB archive budget" >&2
    exit 1
fi
install -m 644 "$out" "$dest/$name"
sha256sum "$dest/$name"
