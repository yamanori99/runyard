//! Releases of runyard on GitHub: find one, download a platform's archive with SHA256SUMS, and
//! check it before anything uses it. An archive is accepted only if (1) its SHA-256 matches
//! SHA256SUMS of the same release, (2) its build provenance verifies with `gh attestation verify`
//! (signed by the release workflow of runyard's repository), and (3) the program in it reports the
//! release's version and is a release build. Nothing is installed here.

use crate::run::Captured;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// The Linux hosts' build: x86-64, statically linked (musl).
pub const HOST_TARGET: &str = "x86_64-unknown-linux-musl";

/// Whether this program is a release build (made by the release workflow from the tag of its
/// version) and not a development build.
pub fn is_release_build() -> bool {
    env!("RUNYARD_CHANNEL") == "release"
}

/// The tag of this program's version: v<version>.
pub fn own_tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// runyard's repository on GitHub as <owner>/<repo> (from Cargo.toml).
pub fn repo() -> String {
    env!("CARGO_PKG_REPOSITORY")
        .trim_start_matches("https://github.com/")
        .trim_end_matches('/')
        .to_string()
}

/// The archive of this machine's platform, if there is a release build for it.
pub fn own_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some(HOST_TARGET),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        _ => None,
    }
}

/// Where releases are downloaded from. A test can point it at a directory laid out the same way
/// (file:// URL); provenance is then not checked, as no workflow signed the test's archives.
fn base() -> (String, bool) {
    match crate::host::test_env("RUNYARD_DOWNLOAD_BASE") {
        Some(b) => (b, false),
        None => (format!("https://github.com/{}/releases", repo()), true),
    }
}

fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut a = vec!["-fsSL", "--retry", "3", "--connect-timeout", "20"];
    a.extend_from_slice(args);
    let o = Captured::program("curl", &a).output()?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

/// Is `t` a tag vX.Y.Z?
pub fn valid_tag(t: &str) -> bool {
    let Some(v) = t.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// The tag of the latest release (GitHub redirects .../releases/latest to .../tag/vX.Y.Z).
pub fn latest_tag() -> Result<String, String> {
    let (base, _) = base();
    let url = format!("{base}/latest");
    let t = if let Some(dir) = base.strip_prefix("file://") {
        fs::read_to_string(Path::new(dir).join("latest"))
            .map_err(|e| format!("{url}: {e}"))?
            .trim()
            .to_string()
    } else {
        // The API answers with the release itself; the redirect of .../releases/latest is cached
        // and can still point to .../releases for minutes after the first release is published.
        latest_from_api().map_err(|e| format!("cannot ask GitHub for the latest release: {e}"))?
    };
    if valid_tag(&t) {
        Ok(t)
    } else {
        Err(format!(
            "cannot tell the latest release of {} (got '{t}'); name one with --release vX.Y.Z",
            repo()
        ))
    }
}

/// The tag of the latest release from GitHub's API: with gh (signed in, so with a higher rate
/// limit), else with curl.
fn latest_from_api() -> Result<String, String> {
    let path = format!("repos/{}/releases/latest", repo());
    if let Ok(o) = Captured::gh(&["api", &path, "--jq", ".tag_name"]).output()
        && o.status.success()
    {
        return Ok(String::from_utf8_lossy(&o.stdout).trim().to_string());
    }
    let body = curl(&[
        "-H",
        "Accept: application/vnd.github+json",
        &format!("https://api.github.com/{path}"),
    ])?;
    serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("tag_name")?.as_str().map(String::from))
        .ok_or_else(|| format!("https://api.github.com/{path} names no tag_name"))
}

/// A downloaded and checked archive, in a private directory deleted on drop.
pub struct Fetched {
    pub dir: PathBuf,
    pub tag: String,
    /// The archive file name: runyard-<tag>-<target>.tar.gz
    pub archive: String,
    /// The unpacked program.
    pub program: PathBuf,
    /// What the program reports for --version.
    pub version: String,
}

impl Drop for Fetched {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// The SHA-256 SHA256SUMS lists for `file`.
pub fn listed_sum(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (sum, name) = l.split_once(char::is_whitespace)?;
        let name = name.trim_start().trim_start_matches('*');
        (name == file && sum.len() == 64 && sum.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| sum.to_ascii_lowercase())
    })
}

/// Download the archive of `target` of release `tag` and check it. `say` reports progress.
pub fn fetch(tag: &str, target: &str, say: &dyn Fn(&str)) -> Result<Fetched, String> {
    if !valid_tag(tag) {
        return Err(format!("'{tag}' is not a release tag (vX.Y.Z)"));
    }
    let (base, provenance) = base();
    let dir = std::env::temp_dir().join(format!(
        "runyard-release-{}-{}",
        std::process::id(),
        sha256_hex(format!("{tag}{target}{:?}", std::time::SystemTime::now()).as_bytes())
            .get(..8)
            .unwrap_or("0")
    ));
    fs::create_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let archive = format!("runyard-{tag}-{target}.tar.gz");
    let mut f = Fetched {
        dir: dir.clone(),
        tag: tag.to_string(),
        archive: archive.clone(),
        program: PathBuf::new(),
        version: String::new(),
    };
    let url = |name: &str| format!("{base}/download/{tag}/{name}");
    let get = |name: &str| -> Result<Vec<u8>, String> {
        curl(&[&url(name)]).map_err(|e| format!("could not download {}: {e}", url(name)))
    };
    let bytes = get(&archive)?;
    let sums = String::from_utf8_lossy(&get("SHA256SUMS")?).to_string();
    let want = listed_sum(&sums, &archive)
        .ok_or_else(|| format!("SHA256SUMS of {tag} lists no {archive}"))?;
    let got = sha256_hex(&bytes);
    if got != want {
        return Err(format!(
            "SHA-256 of {archive} is {got}, SHA256SUMS says {want}"
        ));
    }
    let path = dir.join(&archive);
    fs::write(&path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    fs::write(dir.join("SHA256SUMS"), sums.as_bytes())
        .map_err(|e| format!("cannot write SHA256SUMS: {e}"))?;
    say(&format!("{archive}: SHA-256 matches SHA256SUMS"));
    if provenance {
        let o = Captured::gh(&[
            "attestation",
            "verify",
            &path.to_string_lossy(),
            "--repo",
            &repo(),
        ])
        .output()
        .map_err(|e| format!("cannot run gh to verify the build provenance: {e}"))?;
        if !o.status.success() {
            return Err(format!(
                "the build provenance of {archive} does not verify (gh attestation verify --repo {}): {}",
                repo(),
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        say(&format!(
            "{archive}: built by the release workflow of {} (provenance verified)",
            repo()
        ));
    }
    let unpacked = dir.join("unpacked");
    fs::create_dir(&unpacked).map_err(|e| format!("cannot create {}: {e}", unpacked.display()))?;
    let o = Captured::program(
        "tar",
        &[
            "-xzf",
            &path.to_string_lossy(),
            "-C",
            &unpacked.to_string_lossy(),
        ],
    )
    .output()?;
    if !o.status.success() {
        return Err(format!(
            "cannot unpack {archive}: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    let program = unpacked
        .join(format!("runyard-{tag}-{target}"))
        .join("runyard");
    if !program.is_file() {
        return Err(format!("{archive} has no runyard-{tag}-{target}/runyard"));
    }
    f.program = program;
    Ok(f)
}

/// Is `version` (what a program says for --version) the release build of `tag`?
pub fn is_release_of(version: &str, tag: &str) -> bool {
    let v = tag.trim_start_matches('v');
    version
        .trim()
        .strip_prefix(&format!("runyard {v} ("))
        .and_then(|r| r.strip_suffix(')'))
        .is_some_and(|commit| commit.len() >= 7 && commit.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Run the fetched program (this machine's platform only) and check that it is the release.
pub fn check_runs(f: &mut Fetched) -> Result<(), String> {
    let o = Captured::program(&f.program.to_string_lossy(), &["--version"])
        .output()
        .map_err(|e| format!("the downloaded runyard does not run here: {e}"))?;
    let v = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if !o.status.success() || !is_release_of(&v, &f.tag) {
        return Err(format!(
            "the downloaded runyard says '{v}', not the release build of {}",
            f.tag
        ));
    }
    f.version = v;
    Ok(())
}

/// Put `program` in place of `dest` with one rename, so a running runyard is never half-written.
pub fn install_over(program: &Path, dest: &Path) -> Result<(), String> {
    let dir = dest
        .parent()
        .ok_or_else(|| format!("{} has no directory", dest.display()))?;
    let tmp = dir.join(format!(".runyard.new.{}", std::process::id()));
    fs::copy(program, &tmp).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("cannot make {} executable: {e}", tmp.display()))?;
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot replace {}: {e}", dest.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert!(valid_tag("v0.17.0"));
        assert!(!valid_tag("0.17.0"));
        assert!(!valid_tag("v0.17"));
        assert!(!valid_tag("v0.17.0-rc1"));
    }

    #[test]
    fn a_release_build_and_a_development_build_are_told_apart() {
        assert!(is_release_of("runyard 0.17.0 (abc1234)", "v0.17.0"));
        assert!(!is_release_of(
            "runyard 0.17.0 (abc1234, dev build)",
            "v0.17.0"
        ));
        assert!(!is_release_of("runyard 0.17.1 (abc1234)", "v0.17.0"));
        assert!(!is_release_of("runyard 0.17.0 (commit unknown)", "v0.17.0"));
    }

    #[test]
    fn sums() {
        let s = format!(
            "{}  a.tar.gz\n{} *b.tar.gz\n",
            "a".repeat(64),
            "B".repeat(64)
        );
        assert_eq!(listed_sum(&s, "a.tar.gz"), Some("a".repeat(64)));
        assert_eq!(listed_sum(&s, "b.tar.gz"), Some("b".repeat(64)));
        assert_eq!(listed_sum(&s, "c.tar.gz"), None);
    }
}
