//! `runyard update` on your own machine installs a release: against releases laid out on disk
//! (file:// URLs, test mode), it replaces the program only with an archive whose SHA-256 matches
//! SHA256SUMS and whose program reports the release build of that tag, and changes nothing
//! otherwise. With --dev it installs the published development build the same way (a pre-release
//! version of its commit). A host gets the build this machine runs: a development build only if
//! it is the published one. Linux x86-64 only (the archive name is that platform's).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");
const TARGET: &str = "x86_64-unknown-linux-musl";

struct T {
    dir: PathBuf,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn sh(cmd: &str, dir: &Path) {
    let o = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("{cmd}: {e}"));
    assert!(
        o.status.success(),
        "{cmd}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

impl T {
    fn new(case: &str) -> Option<T> {
        if !(cfg!(target_os = "linux") && cfg!(target_arch = "x86_64")) {
            eprintln!("skipped: needs Linux x86-64");
            return None;
        }
        let dir = std::env::temp_dir().join(format!(
            "runyard-release-update-{case}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap_or_else(|e| panic!("{e}"));
        // the program that updates itself: a copy, never the test's own binary
        fs::copy(BIN, dir.join("bin/runyard")).unwrap_or_else(|e| panic!("{e}"));
        Some(T { dir })
    }

    fn installed(&self) -> PathBuf {
        self.dir.join("bin/runyard")
    }

    /// A release `tag` whose program answers --version with `says`; `sums_ok` false lists a wrong
    /// SHA-256 for it.
    fn release(&self, tag: &str, says: &str, sums_ok: bool) {
        let rel = self.dir.join("rel");
        let d = rel.join("download").join(tag);
        let name = format!("runyard-{tag}-{TARGET}");
        let stage = self.dir.join("stage").join(&name);
        fs::create_dir_all(&stage).unwrap_or_else(|e| panic!("{e}"));
        fs::create_dir_all(&d).unwrap_or_else(|e| panic!("{e}"));
        let prog = stage.join("runyard");
        fs::write(&prog, format!("#!/bin/sh\necho '{says}'\n")).unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("{e}"));
        sh(
            &format!(
                "tar -C {} -czf {}/{name}.tar.gz {name}",
                self.dir.join("stage").display(),
                d.display()
            ),
            &self.dir,
        );
        if sums_ok {
            sh(&format!("sha256sum {name}.tar.gz > SHA256SUMS"), &d);
        } else {
            fs::write(
                d.join("SHA256SUMS"),
                format!("{}  {name}.tar.gz\n", "0".repeat(64)),
            )
            .unwrap_or_else(|e| panic!("{e}"));
        }
        fs::write(rel.join("latest"), format!("{tag}\n")).unwrap_or_else(|e| panic!("{e}"));
    }

    /// The published development build of `commit`, whose program answers --version with `says`.
    fn dev(&self, commit: &str, says: &str) {
        let rel = self.dir.join("rel");
        // one pre-release per build, dev-<12 digits>; `dev-latest` stands in for GitHub's list
        let tag = format!("dev-{}", &commit[..12]);
        let d = rel.join("download").join(&tag);
        fs::create_dir_all(&rel).unwrap_or_else(|e| panic!("{e}"));
        fs::write(rel.join("dev-latest"), format!("{tag}\n")).unwrap_or_else(|e| panic!("{e}"));
        let name = format!("runyard-dev-{commit}-{TARGET}");
        let stage = self.dir.join("stage").join(&name);
        fs::create_dir_all(&stage).unwrap_or_else(|e| panic!("{e}"));
        fs::create_dir_all(&d).unwrap_or_else(|e| panic!("{e}"));
        let prog = stage.join("runyard");
        fs::write(&prog, format!("#!/bin/sh\necho '{says}'\n")).unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("{e}"));
        sh(
            &format!(
                "tar -C {} -czf {}/{name}.tar.gz {name} && cd {} && sha256sum {name}.tar.gz > SHA256SUMS",
                self.dir.join("stage").display(),
                d.display(),
                d.display()
            ),
            &self.dir,
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        output(
            Command::new(self.installed())
                .args(args)
                .env("RUNYARD_TESTING", "1")
                .env(
                    "RUNYARD_DOWNLOAD_BASE",
                    format!("file://{}", self.dir.join("rel").display()),
                )
                .env("HOME", self.dir.join("home"))
                .env_remove("RUNYARD_FILE")
                .env_remove("RUNYARD_FLEET"),
        )
    }

    fn version(&self) -> String {
        let o = output(Command::new(self.installed()).arg("--version"));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }
}

/// Run, retrying while the program is still open for writing in another test's child (a copy
/// made while another thread forks: "Text file busy").
fn output(c: &mut Command) -> Output {
    for _ in 0..50 {
        match c.output() {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            r => return r.unwrap_or_else(|e| panic!("{c:?}: {e}")),
        }
    }
    panic!("{c:?}: text file busy");
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn the_latest_release_replaces_a_development_build() {
    let Some(t) = T::new("latest") else { return };
    t.release("v9.8.7", "runyard 9.8.7 (abcdef1)", true);
    let o = t.run(&["update"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    // the checks in one line, the build by its version
    assert!(out.contains("9.8.7 (abcdef1) checked (SHA-256)"), "{out}");
    assert!(
        !out.contains("SHA256SUMS"),
        "each check only with --verbose: {out}"
    );
    assert!(out.contains("installed at "), "{out}");
    assert!(out.contains("(was 0."), "says what it replaced: {out}");
    assert_eq!(t.version(), "runyard 9.8.7 (abcdef1)");
}

#[test]
fn a_named_release_is_installed() {
    let Some(t) = T::new("named") else { return };
    t.release("v9.8.6", "runyard 9.8.6 (abcdef0)", true);
    t.release("v9.8.7", "runyard 9.8.7 (abcdef1)", true);
    let o = t.run(&["update", "--release", "9.8"]);
    assert!(!o.status.success());
    assert!(text(&o).contains("name a release as X.Y.Z"), "{}", text(&o));
    let o = t.run(&["update", "--release", "9.8.6"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(t.version(), "runyard 9.8.6 (abcdef0)");
}

#[test]
fn an_archive_that_does_not_match_its_sums_changes_nothing() {
    let Some(t) = T::new("badsum") else { return };
    let before = t.version();
    t.release("v9.8.7", "runyard 9.8.7 (abcdef1)", false);
    let o = t.run(&["update"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(out.contains("SHA256SUMS says"), "{out}");
    assert!(out.contains("nothing was installed"), "{out}");
    assert_eq!(t.version(), before);
}

#[test]
fn a_development_build_in_a_release_is_refused() {
    let Some(t) = T::new("devinrel") else { return };
    let before = t.version();
    t.release("v9.8.7", "runyard 9.8.7 (abcdef1, dev build)", true);
    let o = t.run(&["update"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(out.contains("not the release build of v9.8.7"), "{out}");
    assert_eq!(t.version(), before);
    // nothing is left behind next to the program
    let left: Vec<_> = fs::read_dir(t.dir.join("bin"))
        .unwrap_or_else(|e| panic!("{e}"))
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
}

const C: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn the_development_build_is_installed_with_dev() {
    let Some(t) = T::new("dev") else { return };
    t.dev(C, "runyard 9.9.0-DEV (0123456, dev build)");
    let o = t.run(&["update", "--dev", "--verbose"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("SHA-256 matches SHA256SUMS"), "{out}");
    assert!(out.contains("installed at "), "{out}");
    assert!(
        out.contains("back to the latest release: runyard update"),
        "{out}"
    );
    assert_eq!(t.version(), "runyard 9.9.0-DEV (0123456, dev build)");
}

#[test]
fn the_development_build_of_a_release_commit_is_installed_with_dev() {
    // main at a release pull request, before its tag: the version has no pre-release
    let Some(t) = T::new("devrelcommit") else {
        return;
    };
    t.dev(C, "runyard 9.9.0 (0123456, dev build)");
    let o = t.run(&["update", "--dev"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert_eq!(t.version(), "runyard 9.9.0 (0123456, dev build)");
}

#[test]
fn a_development_build_that_is_not_of_its_commit_is_refused() {
    for (case, says) in [
        ("devrel", "runyard 9.9.0 (0123456)"),
        ("devother", "runyard 9.9.0-DEV (7654321, dev build)"),
    ] {
        let Some(t) = T::new(case) else { return };
        let before = t.version();
        t.dev(C, says);
        let o = t.run(&["update", "--dev"]);
        let out = text(&o);
        assert!(!o.status.success(), "{case}: {out}");
        assert!(
            out.contains("not the development build of 0123456"),
            "{case}: {out}"
        );
        assert!(out.contains("nothing was installed"), "{case}: {out}");
        assert_eq!(t.version(), before, "{case}");
    }
}

#[test]
fn without_a_published_development_build_dev_changes_nothing() {
    let Some(t) = T::new("nodev") else { return };
    let before = t.version();
    let o = t.run(&["update", "--dev"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(out.contains("no development build is published"), "{out}");
    assert_eq!(t.version(), before);
}

#[test]
fn a_development_build_gives_a_new_host_only_the_published_one() {
    let Some(t) = T::new("devhost") else { return };
    // this program is a development build of its own commit, not of the published one
    t.dev(C, "runyard 9.9.0-DEV (0123456, dev build)");
    let o = t.run(&["init", "--host", "host-a"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(out.contains("is a development build"), "{out}");
    assert!(
        out.contains("is not published (the newest is 0123456)"),
        "{out}"
    );
    assert!(out.contains("runyard update --dev"), "{out}");
    // a running host gets the build its declaration names, from runyard sync
    for args in [
        vec!["update", "--host", "host-a", "--dev"],
        vec!["update", "--host", "host-a", "--release", "v9.8.7"],
    ] {
        let o = t.run(&args);
        assert!(
            text(&o).contains("runyard sync installs it"),
            "{}",
            text(&o)
        );
    }
}
