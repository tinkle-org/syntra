#!/usr/bin/env python3
"""Build and smoke-test Syntra's native archive and raw Go bindings (not an SDK release)."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib


FIXTURES = Path(__file__).resolve().parent
ROOT = FIXTURES.parents[1]
UNIFFI = "0.31.0"
GENERATOR_VERSION = f"uniffi-bindgen 0.7.1+v{UNIFFI}"
GENERATOR_RUST = "1.100.1"
GENERATOR_REVISION = "0b7fb4ceef12021bd7f790cc516fa9133e001813"
# The build and smoke verifier share the same binding manifest contract.
BINDING_METADATA = {
    "generator_revision": GENERATOR_REVISION,
    "generator_version": GENERATOR_VERSION,
    "sdk_release": False,
}
ARCHIVE = "libsyntra_ffi.a"
BINDING_FILES = ("syntra_ffi.go", "syntra.h")
MANIFEST = "manifest.json"
HOSTS = {
    ("linux", "amd64"): "x86_64-unknown-linux-gnu",
    ("linux", "arm64"): "aarch64-unknown-linux-gnu",
    ("darwin", "arm64"): "aarch64-apple-darwin",
}


def run(*args, cwd=ROOT, env=None, capture=False):
    """Run a checked command from the Rust checkout unless given another cwd."""
    return subprocess.run(args, cwd=cwd, env=env, check=True, text=True,
                          stdout=subprocess.PIPE if capture else None).stdout


def sha256(path):
    """Hash the exact artifact bytes without loading an archive into memory."""
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def source_info():
    """Identify the checked-out workspace and enforce the CI cleanliness gate."""
    commit = run("git", "rev-parse", "--verify", "HEAD", capture=True).strip()
    status = run("git", "status", "--porcelain", "--untracked-files=all", capture=True)
    if status and (os.environ.get("CI") or os.environ.get("GITHUB_ACTIONS")):
        raise SystemExit(f"CI requires a clean Rust checkout:\n{status}")
    lock = (ROOT / "Cargo.lock").read_bytes()
    packages = tomllib.loads(lock.decode())["package"]
    versions = [p["version"] for p in packages if p["name"] == "uniffi"]
    if versions != [UNIFFI]:
        raise SystemExit(f"Cargo.lock must contain exactly UniFFI {UNIFFI}; found {versions}")
    version = tomllib.loads((ROOT / "crates/syntra-ffi/Cargo.toml").read_text())["package"]["version"]
    if version == {"workspace": True}:
        version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    if not isinstance(version, str) or not version or [
        p["version"] for p in packages if p["name"] == "syntra-ffi" and "source" not in p
    ] != [version]:
        raise SystemExit("Cargo.lock must match the syntra-ffi crate version")
    return {
        "source_commit": commit,
        "source_state": "dirty" if status else "clean",
        "cargo_lock_sha256": hashlib.sha256(lock).hexdigest(),
        "crate_version": version,
    }


def mark_dirty(source):
    """Make clear that a local dirty build is not commit-only provenance."""
    if source["source_state"] == "dirty":
        print("DIRTY LOCAL ONLY: artifacts may include uncommitted Rust source; not CI evidence.",
              file=sys.stderr, flush=True)


def check_archive(archive, target):
    """Require a regular static archive and enforce the Linux size limit."""
    size = archive.stat().st_size
    with archive.open("rb") as stream:
        if size <= 8 or stream.read(8) != b"!<arch>\n":
            raise SystemExit(f"{archive}: expected a nonempty static archive")
    if target.endswith("-linux-gnu") and size > 100 * 1024**2:
        raise SystemExit(f"{archive}: {size} bytes exceeds the 100 MiB Linux limit")


def write_manifest(directory, files, **fields):
    """Record source provenance and the SHA-256 of each output file."""
    data = {**fields, "sha256": {name: sha256(directory / name) for name in files}}
    (directory / MANIFEST).write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def install_generator(root):
    """Install the pinned generator independently of the workspace Rust version."""
    run("rustup", "toolchain", "install", GENERATOR_RUST, "--profile", "minimal")
    run("cargo", f"+{GENERATOR_RUST}", "install", "--locked", "--debug", "--jobs", "2",
        "--git", "https://github.com/NordSecurity/uniffi-bindgen-go", "--rev", GENERATOR_REVISION,
        "--root", root, "uniffi-bindgen-go", env={**os.environ, "CARGO_PROFILE_DEV_DEBUG": "0"})
    print(root / "bin/uniffi-bindgen-go", flush=True)


def build(out, generator):
    """Build the native archive and optionally generate the raw Go/header pair."""
    if out.exists() and (not out.is_dir() or any(out.iterdir())):
        raise SystemExit("--out must be a new or empty directory")
    if out == ROOT or (out.is_relative_to(ROOT) and subprocess.run(
        ["git", "check-ignore", "-q", "--", out.relative_to(ROOT).as_posix() + "/"], cwd=ROOT
    ).returncode != 0):
        raise SystemExit("Use --out outside the checkout or in a Git-ignored directory")
    source = source_info()
    mark_dirty(source)
    rust_version = run("rustc", "-vV", capture=True).splitlines()
    target = next((line.removeprefix("host: ") for line in rust_version if line.startswith("host: ")), "")
    if target not in HOSTS.values():
        raise SystemExit(f"Unsupported native Rust target: {target}")
    if generator and run(generator, "--version", capture=True).strip() != GENERATOR_VERSION:
        raise SystemExit(f"Expected {GENERATOR_VERSION}; use install-generator")
    print(f"{rust_version[0]} | {target}", flush=True)

    with tempfile.TemporaryDirectory(prefix="syntra-uniffi-build-") as tmp:
        work = Path(tmp).resolve()
        target_dir = work / "target"
        cargo = (
            "cargo", "rustc", "--locked", "--release", "--lib", "-p", "syntra-ffi",
            "--no-default-features", "--features", "uniffi", "--target", target,
            "--target-dir", target_dir, "--crate-type",
        )
        lib_dir = target_dir / target / "release"
        run(*cargo, "staticlib")
        native = work / "native"
        native.mkdir()
        archive = native / ARCHIVE
        shutil.copyfile(lib_dir / ARCHIVE, archive)
        darwin = target.endswith("-apple-darwin")
        # Apple's strip can break coalescing of Rust symbols in static archives.
        if not darwin:
            run("strip", "--strip-debug", archive)
        check_archive(archive, target)
        write_manifest(native, (ARCHIVE,), **source, target=target, rustc=rust_version[0])

        if generator:
            run(*cargo, "cdylib")
            library = lib_dir / ("libsyntra_ffi.dylib" if darwin else "libsyntra_ffi.so")
            # Bindgen runs Cargo metadata without --locked; prefetch and run it offline.
            run("cargo", "fetch", "--locked")
            raw = work / "raw"
            run(generator, "--library", "--crate", "syntra_ffi", "--no-format", "--out-dir", raw, library,
                env={**os.environ, "CARGO_NET_OFFLINE": "true"})
            bindings = raw / "syntra"
            emitted = {p.relative_to(raw).as_posix() for p in raw.rglob("*") if not p.is_dir()}
            if emitted != {f"syntra/{name}" for name in BINDING_FILES}:
                raise SystemExit(f"Expected only one Go file and one header from bindgen; found {sorted(emitted)}")
            # A supplied local binary is trusted to be from the pin after the version check.
            write_manifest(bindings, BINDING_FILES, **source, **BINDING_METADATA)

        if source_info() != source:
            raise SystemExit("Rust source provenance changed during the build; use a fresh output directory and retry")
        out.mkdir(parents=True, exist_ok=True)
        shutil.copytree(native, out / "native")
        if generator:
            shutil.copytree(bindings, out / "bindings")
        print(f"Saved smoke-only inputs to {out}", flush=True)


def stage_verified(directory, dest, names, **expected):
    """Verify typed provenance fields and hash each private copy used by cgo."""
    path = directory / MANIFEST
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise SystemExit(f"{path}: expected a JSON object")
    for key, value in expected.items():
        actual = data.get(key)
        # Python considers False equal to 0 and 0.0, but JSON types must match.
        if type(actual) is not type(value) or actual != value:
            raise SystemExit(f"{path}: {key} does not match (expected {value!r})")
    hashes = data.get("sha256")
    if not isinstance(hashes, dict) or hashes.keys() != set(names):
        raise SystemExit(f"{path}: expected SHA-256 entries for {', '.join(names)}")
    for name in names:
        artifact = directory / name
        if artifact.is_symlink() or not artifact.is_file() or not artifact.stat().st_size:
            raise SystemExit(f"{artifact}: expected a nonempty regular file")
        if name == ARCHIVE:
            check_archive(artifact, expected["target"])
        staged = dest / name
        shutil.copyfile(artifact, staged)
        if sha256(staged) != hashes[name]:
            raise SystemExit(f"{artifact}: SHA-256 mismatch")


def smoke(native, bindings):
    """Run the TCP callback/join fixture using only the verified static archive."""
    source = source_info()
    mark_dirty(source)
    env = {**os.environ, "GOENV": "off", "GOFLAGS": "", "GOWORK": "off", "GOPROXY": "off",
           "GOTOOLCHAIN": "local", "CGO_ENABLED": "1"}
    host = tuple(run("go", "env", "GOHOSTOS", "GOHOSTARCH", env=env, capture=True).split())
    if host not in HOSTS:
        raise SystemExit(f"Unsupported Go smoke host: {'/'.join(host)}")
    target = HOSTS[host]
    libs = ("-ldl -lpthread -lm -lrt -lutil" if host[0] == "linux"
            else "-framework Security -framework CoreFoundation -lresolv -liconv")

    with tempfile.TemporaryDirectory(prefix="syntra-uniffi-smoke-") as tmp:
        module = Path(tmp).resolve()
        package = module / "syntra"
        package.mkdir()
        stage_verified(native, package, (ARCHIVE,), **source, target=target)
        stage_verified(bindings, package, BINDING_FILES, **source, **BINDING_METADATA)
        shutil.copyfile(FIXTURES / "smoke_test.go", module / "smoke_test.go")
        (module / "go.mod").write_text("module example.com/syntra-uniffi-smoke\n\ngo 1.23.0\n", encoding="utf-8")
        print(f"Testing {source['source_commit']} ({source['source_state']}) on {target}", flush=True)
        # An explicit archive filename avoids -l preferring a shared library.
        run("go", "test", "-mod=readonly", "-count=1", "-timeout=45s", "-v", "./...", cwd=module,
            env={**env, "GOOS": host[0], "GOARCH": host[1], "CGO_LDFLAGS": f'"{package / ARCHIVE}" {libs}'})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    install = commands.add_parser("install-generator", help="install the pinned Go bindgen")
    install.add_argument("--root", required=True, type=Path, help="install prefix (binary goes under bin/)")
    build_cmd = commands.add_parser("build", help="build the archive and optionally generate raw bindings")
    build_cmd.add_argument("--out", required=True, type=Path, help="new or empty output directory, preferably outside checkout")
    build_cmd.add_argument("--generator", type=Path, help="path to the pinned uniffi-bindgen-go binary")
    smoke_cmd = commands.add_parser("smoke", help="verify manifests and run the statically linked Go fixture")
    smoke_cmd.add_argument("--native", required=True, type=Path, help="native output directory for this host")
    smoke_cmd.add_argument("--bindings", required=True, type=Path, help="raw bindings from the same Rust revision")
    args = parser.parse_args()
    try:
        if args.command == "install-generator":
            install_generator(args.root.resolve())
        elif args.command == "build":
            build(args.out.resolve(), args.generator.resolve() if args.generator else None)
        else:
            smoke(args.native.resolve(), args.bindings.resolve())
    except subprocess.CalledProcessError as exc:
        parser.exit(1, f"{exc}\n")
    except (OSError, ValueError) as exc:
        parser.exit(1, f"{exc}\n")


if __name__ == "__main__":
    main()
