//! Records the git commit the binary is built from, so that `runyard update` can tell whether
//! the installed command is older than the checkout. Empty when git or the checkout is missing.

use std::process::Command;

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let commit = Command::new("git")
        .args(["-c", "safe.directory=*", "rev-parse", "HEAD"])
        .current_dir(&dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=RUNYARD_COMMIT={commit}");
    // `runyard --version`: the version says which release this is, the commit which build.
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let short = if commit.len() >= 7 {
        &commit[..7]
    } else {
        "commit unknown"
    };
    // A release build: made by the release workflow (RUNYARD_RELEASE_BUILD=1) from the commit of
    // the tag v<version>. Every other build is a development build and says so.
    let tagged = Command::new("git")
        .args(["-c", "safe.directory=*", "tag", "--points-at", "HEAD"])
        .current_dir(&dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|t| t.trim() == format!("v{version}"))
        });
    let release = std::env::var("RUNYARD_RELEASE_BUILD").is_ok_and(|v| v == "1") && tagged;
    println!("cargo:rerun-if-env-changed=RUNYARD_RELEASE_BUILD");
    println!(
        "cargo:rustc-env=RUNYARD_CHANNEL={}",
        if release { "release" } else { "dev" }
    );
    if release {
        println!("cargo:rustc-env=RUNYARD_VERSION_LONG={version} ({short})");
    } else {
        println!("cargo:rustc-env=RUNYARD_VERSION_LONG={version} ({short}, dev build)");
    }
    // Rebuild when the commit changes (the checkout's .git, wherever the manifest is in it).
    let git_dir = Command::new("git")
        .args(["-c", "safe.directory=*", "rev-parse", "--absolute-git-dir"])
        .current_dir(&dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if let Some(g) = git_dir {
        for f in ["HEAD", "refs/heads", "refs/tags", "packed-refs"] {
            println!("cargo:rerun-if-changed={g}/{f}");
        }
    }
}
