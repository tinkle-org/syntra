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
    fs::copy(root.join("LICENSE"), out.join("LICENSE"))?;
    fs::copy(root.join("rust/bridge/go/NOTICE"), out.join("NOTICE"))?;
    fs::copy(root.join("rust/bridge/go/README.go.md"), out.join("README.md"))?;
    let headers = out.join("internal/ffi");
    fs::create_dir_all(&headers)?;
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
