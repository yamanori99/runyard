//! Records the git commit the binary is built from, so that `runyard update` can tell whether
//! the installed command is older than the checkout. Empty when git or the checkout is missing.

use std::process::Command;

/// Commits since the last release tag (v<x.y.z>), from `git describe`; None without one.
fn dev_number(dir: &str) -> Option<u64> {
    let o = Command::new("git")
        .args([
            "-c",
            "safe.directory=*",
            "describe",
            "--tags",
            "--long",
            "--match",
            "v[0-9]*.[0-9]*.[0-9]*",
        ])
        .current_dir(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    // v0.20.0-42-g2c36742
    let d = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let mut parts = d.rsplitn(3, '-');
    let _hash = parts.next()?;
    parts.next()?.parse().ok()
}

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
    // Where the build comes from, which `--version` and sync always show:
    // - release: made by the release workflow (RUNYARD_RELEASE_BUILD=1) from the commit of the
    //   tag v<version>;
    // - dev: made by the development build workflow (RUNYARD_DEV_BUILD=1), published and checked
    //   like a release;
    // - local: anything else, such as `cargo install` or `cargo build` in a checkout.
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
    let dev = std::env::var("RUNYARD_DEV_BUILD").is_ok_and(|v| v == "1");
    println!("cargo:rerun-if-env-changed=RUNYARD_RELEASE_BUILD");
    println!("cargo:rerun-if-env-changed=RUNYARD_DEV_BUILD");
    let channel = if release {
        "release"
    } else if dev {
        "dev"
    } else {
        "local"
    };
    println!("cargo:rustc-env=RUNYARD_CHANNEL={channel}");
    if release {
        println!("cargo:rustc-env=RUNYARD_VERSION_LONG={version} ({short})");
    } else {
        // A development build of a -DEV version is numbered as Julia's are: 0.21.0-DEV.42 is the
        // 42nd commit after the last release tag. The commit stays what identifies a build; the
        // number only tells builds apart at a glance. Without the history (a shallow clone), none.
        let shown = match dev_number(&dir) {
            Some(n) if version.ends_with("-DEV") => format!("{version}.{n}"),
            _ => version.clone(),
        };
        let what = if dev { "dev build" } else { "built locally" };
        println!("cargo:rustc-env=RUNYARD_VERSION_LONG={shown} ({short}, {what})");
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
