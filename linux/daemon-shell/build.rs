//! Works out which build this is, for `BUILD_ID`: the commit it was built from, and `-dirty` after it
//! if the tree had changes that weren't committed. GUESTHOUSE_BUILD_ID names it outright, for a build
//! where git can't be asked. A build from neither is `unknown`.

use std::env;
use std::process::Command;

/// Runs git in the crate's folder and gives what it printed, if it ran and succeeded.
fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git").args(arguments).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| text.trim().to_owned())
}

fn from_git() -> Option<String> {
    let commit = git(&["rev-parse", "--short=12", "HEAD"]).filter(|commit| !commit.is_empty())?;
    // Untracked files are left out: they are not in the build, and a target folder is one.
    let status = git(&["status", "--porcelain", "--untracked-files=no"]);
    let dirty = status.is_none_or(|status| !status.is_empty());
    // The build is looked at again when the commit changes or something is staged. A file edited after
    // that goes unseen until then, so a `-dirty` is as of the last time this ran.
    for file in ["HEAD", "index"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git(&["rev-parse", "--git-path", &branch])
    {
        println!("cargo:rerun-if-changed={path}");
    }
    Some(if dirty { format!("{commit}-dirty") } else { commit })
}

fn main() {
    println!("cargo:rerun-if-env-changed=GUESTHOUSE_BUILD_ID");
    let named = env::var("GUESTHOUSE_BUILD_ID").ok().filter(|id| !id.trim().is_empty());
    let id = named.map(|id| id.trim().to_owned()).or_else(from_git).unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=GUESTHOUSE_BUILD_ID={id}");
}
