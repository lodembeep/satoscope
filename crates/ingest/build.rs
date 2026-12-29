//! Gives the library the commit it is built from, as `SATOSCOPE_COMMIT`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The files that make up the program, in the workspace.
const CODE: [&str; 3] = ["crates", "Cargo.toml", "Cargo.lock"];

fn main() {
    let manifest = env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo");
    let commit = commit(&Path::new(&manifest).join("../.."));
    let commit = commit.as_deref().unwrap_or("unknown commit");
    println!("cargo::rustc-env=SATOSCOPE_COMMIT={commit}");
}

/// The commit of the workspace at `root`, or `None` if it is not the top of
/// a repository of its own, or there is no `git`. Also tells cargo what to
/// watch, so that the answer does not go stale.
fn commit(root: &Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    // A copy of the source may lie inside some other repository.
    let top = git(&root, &["rev-parse", "--show-toplevel"])?;
    if PathBuf::from(top).canonicalize().ok()? != root {
        return None;
    }

    let hash = git(&root, &["rev-parse", "--short=12", "HEAD"])?;
    let mut status = vec!["status", "--porcelain", "--untracked-files=no", "--"];
    status.extend(CODE);
    let dirty = !git(&root, &status)?.is_empty();

    // A commit moves `HEAD` or a branch, which may be packed.
    let refs = ["HEAD", "refs/heads", "packed-refs"]
        .iter()
        .filter_map(|name| git(&root, &["rev-parse", "--git-path", name]));
    for path in CODE.iter().map(ToString::to_string).chain(refs) {
        let path = root.join(path);
        // A path that is not there would run this on every build.
        if path.exists() {
            println!("cargo::rerun-if-changed={}", path.display());
        }
    }

    Some(if dirty { format!("{hash}-dirty") } else { hash })
}

/// What `git` prints, run in `dir`, or `None` if it fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    Some(
        String::from_utf8(output.stdout)
            .ok()?
            .trim_end()
            .to_string(),
    )
}
