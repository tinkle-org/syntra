//! Generate module sources from the Rust bridge into an empty directory.
//! Built with rustc directly so regeneration needs no network or Cargo dependencies.
mod go;

use std::{env, fs, io, path::Path, process::Command};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().collect();
    if args.len() != 3 {
        return Err(io::Error::other(
            "expected repository root and empty output directory",
        ));
    }
    let (root, out) = (Path::new(&args[1]), Path::new(&args[2]));
    go::generate(root, out)?;
    if !Command::new("gofmt")
        .arg("-w")
        .arg(out.join("syntra_gen.go"))
        .status()?
        .success()
    {
        return Err(io::Error::other("formatting generated Go failed"));
    }
    fs::write(
        out.join("go.mod"),
        "module github.com/tinkle-org/syntra/go\n\ngo 1.23\n",
    )?;
    let bridge = root.join("rust/bridge/ffi");
    let bindings = root.join("rust/bridge/go");
    fs::copy(root.join("LICENSE"), out.join("LICENSE"))?;
    fs::copy(bindings.join("NOTICE"), out.join("NOTICE"))?;
    fs::copy(bindings.join("README.go.md"), out.join("README.md"))?;
    for name in [
        "client_controls.go",
        "gateway.go",
        "provider_gateway.go",
        "provider_media.go",
        "provider_terminal.go",
        "recovery_client.go",
        "recovery_host.go",
        "routes.go",
        "wss.go",
    ] {
        fs::copy(bindings.join(name), out.join(name))?;
    }
    let headers = out.join("internal/ffi");
    for name in [
        "syntra_go.h",
        "syntra_managed.h",
        "syntra_production.h",
        "syntra_recovery.h",
    ] {
        fs::copy(bridge.join("include").join(name), headers.join(name))?;
    }
    Ok(())
}
