//! install.sh against a release laid out on disk (file:// URLs): it installs only a binary whose
//! SHA-256 matches SHA256SUMS and whose --version is the requested release, and changes nothing
//! otherwise. Linux x86-64 only (the archive name is that platform's).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");
const ROOT: &str = env!("CARGO_MANIFEST_DIR");

struct T {
    dir: PathBuf,
    tag: String,
    name: String,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run(c: &mut Command) -> Output {
    c.output().unwrap_or_else(|e| panic!("{c:?}: {e}"))
}

impl T {
    fn new(case: &str) -> Option<T> {
        if !(cfg!(target_os = "linux") && cfg!(target_arch = "x86_64")) {
            eprintln!("skipped: needs Linux x86-64");
            return None;
        }
        let dir =
            std::env::temp_dir().join(format!("runyard-install-{case}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let v =
            String::from_utf8_lossy(&run(Command::new(BIN).arg("--version")).stdout).to_string();
        let version = v.split_whitespace().nth(1).unwrap_or("").to_string();
        let tag = format!("v{version}");
        let name = format!("runyard-{tag}-x86_64-unknown-linux-musl");
        Some(T { dir, tag, name })
    }

    fn rel(&self) -> PathBuf {
        self.dir.join("rel/download").join(&self.tag)
    }

    fn archive(&self) -> PathBuf {
        self.rel().join(format!("{}.tar.gz", self.name))
    }

    fn installed(&self) -> PathBuf {
        self.dir.join("bin/runyard")
    }

    /// Lay out a release that packages `bin`.
    fn release(&self, bin: &Path) {
        let _ = fs::remove_dir_all(self.dir.join("rel"));
        let _ = fs::remove_dir_all(self.dir.join("stage"));
        let stage = self.dir.join("stage").join(&self.name);
        fs::create_dir_all(&stage).unwrap_or_else(|e| panic!("{e}"));
        fs::create_dir_all(self.rel()).unwrap_or_else(|e| panic!("{e}"));
        fs::copy(bin, stage.join("runyard")).unwrap_or_else(|e| panic!("{e}"));
        let st = run(Command::new("tar")
            .arg("-C")
            .arg(self.dir.join("stage"))
            .arg("-czf")
            .arg(self.archive())
            .arg(&self.name));
        assert!(st.status.success());
        let sums = run(Command::new("sha256sum")
            .arg(format!("{}.tar.gz", self.name))
            .current_dir(self.rel()));
        assert!(sums.status.success());
        fs::write(self.rel().join("SHA256SUMS"), sums.stdout).unwrap_or_else(|e| panic!("{e}"));
    }

    /// A stand-in gh on PATH: it records its arguments and answers `attestation verify` with
    /// `rc`.
    fn gh(&self, rc: i32) -> PathBuf {
        let d = self.dir.join("gh-bin");
        fs::create_dir_all(&d).unwrap_or_else(|e| panic!("{e}"));
        let f = d.join("gh");
        fs::write(
            &f,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit {rc}\n",
                self.dir.join("gh.log").display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("{e}"));
        d
    }

    fn gh_log(&self) -> String {
        fs::read_to_string(self.dir.join("gh.log")).unwrap_or_default()
    }

    /// Run install.sh with a stand-in gh whose provenance check passes; (success, output).
    fn install(&self, repo: Option<&str>) -> (bool, String) {
        let gh = self.gh(0);
        let path = format!(
            "{}:{}",
            gh.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        self.install_with(repo, &path, None)
    }

    /// Run install.sh with this PATH and RUNYARD_VERIFY_PROVENANCE; (success, output).
    fn install_with(&self, repo: Option<&str>, path: &str, verify: Option<&str>) -> (bool, String) {
        let mut c = Command::new("sh");
        c.env("PATH", path);
        match verify {
            Some(v) => c.env("RUNYARD_VERIFY_PROVENANCE", v),
            None => c.env_remove("RUNYARD_VERIFY_PROVENANCE"),
        };
        c.arg(Path::new(ROOT).join("install.sh"))
            .env("RUNYARD_VERSION", &self.tag)
            .env(
                "RUNYARD_DOWNLOAD_BASE",
                format!("file://{}/rel", self.dir.display()),
            )
            .env("RUNYARD_BIN_DIR", self.dir.join("bin"))
            .env_remove("RUNYARD_REPO");
        if let Some(r) = repo {
            c.env("RUNYARD_REPO", r);
        }
        let o = run(&mut c);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        (o.status.success(), text)
    }
}

#[test]
fn a_release_whose_sha256_matches_is_installed() {
    let Some(t) = T::new("ok") else { return };
    t.release(Path::new(BIN));
    let (ok, out) = t.install(Some("example/runyard"));
    assert!(ok, "{out}");
    assert!(out.contains("SHA-256 matches SHA256SUMS"), "{out}");
    let v = run(Command::new(t.installed()).arg("--version"));
    let want = format!("runyard {} ", t.tag.trim_start_matches('v'));
    assert!(String::from_utf8_lossy(&v.stdout).starts_with(&want));
}

#[test]
fn an_archive_changed_after_sha256sums_was_made_is_refused() {
    let Some(t) = T::new("changed") else { return };
    t.release(Path::new(BIN));
    let mut data = fs::read(t.archive()).unwrap_or_else(|e| panic!("{e}"));
    data.push(b'x');
    fs::write(t.archive(), data).unwrap_or_else(|e| panic!("{e}"));
    let (ok, out) = t.install(Some("example/runyard"));
    assert!(!ok && !t.installed().exists(), "{out}");
    assert!(out.contains("SHA256SUMS says"), "{out}");
}

#[test]
fn an_archive_that_sha256sums_does_not_list_is_refused() {
    let Some(t) = T::new("unlisted") else { return };
    t.release(Path::new(BIN));
    fs::write(t.rel().join("SHA256SUMS"), "").unwrap_or_else(|e| panic!("{e}"));
    let (ok, out) = t.install(Some("example/runyard"));
    assert!(!ok && !t.installed().exists(), "{out}");
    assert!(out.contains("lists no"), "{out}");
}

#[test]
fn a_binary_of_another_version_is_refused() {
    // checksum right, wrong release
    let Some(t) = T::new("other") else { return };
    let other = t.dir.join("other");
    fs::write(&other, "#!/bin/sh\necho \"runyard 0.0.1 (0000000)\"\n")
        .unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&other, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("{e}"));
    t.release(&other);
    let (ok, out) = t.install(Some("example/runyard"));
    assert!(!ok && !t.installed().exists(), "{out}");
    assert!(out.contains(&format!("not {}", t.tag)), "{out}");
}

#[test]
fn a_release_that_cannot_be_downloaded_installs_nothing() {
    let Some(t) = T::new("missing") else { return };
    let (ok, out) = t.install(Some("example/runyard"));
    assert!(!ok && !t.installed().exists(), "{out}");
    assert!(out.contains("nothing was installed"), "{out}");
}

#[test]
fn without_runyard_repo_it_says_what_to_set() {
    let Some(t) = T::new("norepo") else { return };
    let (ok, out) = t.install(None);
    assert!(!ok, "{out}");
    assert!(out.contains("set RUNYARD_REPO"), "{out}");
}

#[test]
fn the_provenance_must_name_the_release_workflow_and_the_tag() {
    let Some(t) = T::new("provenance") else {
        return;
    };
    t.release(Path::new(BIN));
    let (ok, out) = t.install(Some("example/runyard"));
    assert!(ok, "{out}");
    let log = t.gh_log();
    for want in [
        "attestation verify",
        "--repo example/runyard",
        "--signer-workflow example/runyard/.github/workflows/release.yml",
        &format!("--source-ref refs/tags/{}", t.tag),
        "--deny-self-hosted-runners",
    ] {
        assert!(log.contains(want), "gh was not asked for {want}: {log}");
    }
    // a provenance that does not verify: nothing installed
    let _ = fs::remove_file(t.installed());
    let gh = t.gh(1);
    let path = format!(
        "{}:{}",
        gh.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let (ok, out) = t.install_with(Some("example/runyard"), &path, None);
    assert!(!ok && out.contains("does not verify"), "{out}");
    assert!(!t.installed().exists());
}

#[test]
fn without_gh_nothing_is_installed_unless_the_check_is_turned_off() {
    let Some(t) = T::new("nogh") else { return };
    t.release(Path::new(BIN));
    // a PATH with the tools install.sh uses, and no gh
    let tools = t.dir.join("tools");
    fs::create_dir_all(&tools).unwrap_or_else(|e| panic!("{e}"));
    for tool in [
        "sh",
        "curl",
        "tar",
        "gzip",
        "awk",
        "sha256sum",
        "cut",
        "mktemp",
        "mkdir",
        "cp",
        "mv",
        "chmod",
        "rm",
        "sed",
        "head",
        "uname",
        "cat",
    ] {
        // the system's own tools, not wrappers a shell may put first on PATH
        let at = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| Path::new(d).join(tool))
            .find(|p| p.is_file());
        if let Some(at) = at {
            let _ = std::os::unix::fs::symlink(at, tools.join(tool));
        }
    }
    let path = tools.display().to_string();
    let (ok, out) = t.install_with(Some("example/runyard"), &path, None);
    assert!(!ok && out.contains("gh is needed"), "{out}");
    assert!(!t.installed().exists());
    let (ok, out) = t.install_with(Some("example/runyard"), &path, Some("0"));
    assert!(ok && out.contains("NOT verified"), "{out}");
    assert!(t.installed().exists());
}
