//! Builds `src/shim.rs` as a library of its own, to be loaded in front of
//! the C library. It is never linked into anything.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=src/shim.rs");
    // The library is empty elsewhere, see `src/lib.rs`.
    if env::var_os("CARGO_CFG_TARGET_OS").is_none_or(|os| os != "linux") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("set by cargo"));
    let library = out.join("libshim.so");

    let status = Command::new(env::var_os("RUSTC").expect("set by cargo"))
        .args(["--edition=2024", "--crate-type=cdylib", "--crate-name=shim"])
        .args(["-C", "opt-level=2", "-D", "warnings", "-o"])
        .arg(&library)
        .arg("src/shim.rs")
        .status()
        .expect("rustc runs");

    assert!(status.success(), "the shim does not build");
    println!("cargo::rustc-env=FAULTS_LIBRARY={}", library.display());
}
