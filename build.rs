//! Records the short commit hash for the title row and `--version`. A trailing `+` means the
//! build includes uncommitted changes. Builds without git just leave it out.

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let mut commit = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"]);
    if !commit.is_empty() && dirty.is_some_and(|s| !s.is_empty()) {
        commit.push('+');
    }
    let mut version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    if !commit.is_empty() {
        version = format!("{version} ({commit})");
    }
    println!("cargo:rustc-env=RSBSKY_COMMIT={commit}");
    println!("cargo:rustc-env=RSBSKY_VERSION={version}");

    // Rebuild the hash when the sources, the checked-out commit or the index change.
    for path in ["build.rs", "src"] {
        println!("cargo:rerun-if-changed={path}");
    }
    for name in ["HEAD", "index", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", name])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
