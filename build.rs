//! Records the git commit the binary is built from, so that `lab-runner update` can tell whether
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
    println!("cargo:rustc-env=LAB_RUNNER_COMMIT={commit}");
    // `lab-runner --version`: the version says which release this is, the commit which build.
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let short = if commit.len() >= 7 {
        &commit[..7]
    } else {
        "commit unknown"
    };
    println!("cargo:rustc-env=LAB_RUNNER_VERSION_LONG={version} ({short})");
    // Rebuild when the commit changes (the checkout's .git, wherever the manifest is in it).
    let git_dir = Command::new("git")
        .args(["-c", "safe.directory=*", "rev-parse", "--absolute-git-dir"])
        .current_dir(&dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if let Some(g) = git_dir {
        for f in ["HEAD", "refs/heads", "packed-refs"] {
            println!("cargo:rerun-if-changed={g}/{f}");
        }
    }
}
