//! Puts the commit a build was made from into `hm --version`, so that two
//! builds of one release can be told apart: `hm 1.2.0 (37ea91e5)`.
//!
//! The commit is the one checked out when the build ran; uncommitted changes
//! are not noted. `HM_BUILD_COMMIT` overrides it, for a build from a source
//! archive with no repository. With neither, the version is the bare release.

use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo:rerun-if-env-changed=HM_BUILD_COMMIT");
    let commit = std::env::var("HM_BUILD_COMMIT")
        .ok()
        .filter(|c| !c.is_empty())
        .or_else(|| git(&["rev-parse", "--short=8", "HEAD"]));

    // Run again when HEAD moves: a checkout changes HEAD, a commit changes the
    // branch's ref, and a gc moves refs into packed-refs. `--git-path` finds
    // each of them in a worktree too.
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        for path in ["HEAD", branch.as_str(), "packed-refs"] {
            if let Some(file) = git(&["rev-parse", "--git-path", path]) {
                let file = PathBuf::from(file);
                if file.exists() {
                    println!("cargo:rerun-if-changed={}", file.display());
                }
            }
        }
    } else if let Some(file) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={file}");
    }

    let version = env!("CARGO_PKG_VERSION");
    let long = match commit {
        Some(commit) => format!("{version} ({commit})"),
        None => version.to_string(),
    };
    println!("cargo:rustc-env=HM_LONG_VERSION={long}");
}
