//! `cargo xtask skew-test`: this checkout's runyard syncs a host that an older runyard set up.
//! The program on your machine and the one on a host are often of different versions (a host is
//! updated by the sync itself), and the newer program must work with what the older one left:
//! its commands, its settings and its units.
//!
//! For each older build (a host never goes back): the newest release older than this commit, for
//! a patch also the first release of its line (X.Y.0), the oldest release a new version takes
//! over (`OLDEST_FROM` in src/host/update/upgrade.rs), and the newest development build unless it
//! is newer (on a release branch, main's builds are): a fresh container (the image of
//! systemd-test, systemd as PID 1) is set up as a host by that build's own `runyard init --host`,
//! which downloads it from GitHub and verifies it as on a real host. Then this checkout's runyard
//! runs `sync --yes` with a declaration that pins the development build of this commit, laid out
//! on disk as GitHub publishes one (RUNYARD_DOWNLOAD_BASE). The host must end on this commit's
//! build with runyard-master running, and a second sync must find everything as declared.
//!
//! ssh is a stand-in that runs the command in the container as the operator `hostadmin`, whose sudo
//! asks no password there (never on a real host). The host fetches its source from GitHub, so the
//! commit must have been pushed; needs Docker with privileged containers, network access to
//! GitHub, and gh with a token (GH_TOKEN) for the provenance checks.

use crate::systemd::{NAME, R, build, docker, must, sh, start_container};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REPO: &str = "yamanori99/runyard";
const TARGET: &str = "x86_64-unknown-linux-musl";
const HOST: &str = "skew-host";

/// An older build that sets the host up: what it is called here, and its program.
struct Old {
    what: String,
    program: PathBuf,
    /// the tag of a development build: a newer one replaces it (only the newest is kept)
    dev: Option<String>,
}

/// Which older builds to start from: all (the default), or one kind, so that CI can run them side
/// by side: the newest release (and a patch's X.Y.0), the oldest release taken over, the newest
/// development build.
#[derive(Clone, Copy, PartialEq)]
pub enum From {
    All,
    Release,
    Oldest,
    Dev,
}

impl From {
    pub fn parse(s: &str) -> Result<From, String> {
        match s {
            "release" => Ok(From::Release),
            "oldest" => Ok(From::Oldest),
            "dev" => Ok(From::Dev),
            _ => Err(format!("skew-test: --from {s}: release, oldest or dev")),
        }
    }
}

/// The oldest release a new version takes over, as src/host/update/upgrade.rs declares it
/// (`pub const OLDEST_FROM: (u64, u64, u64) = (0, 21, 0);`).
fn oldest_from(root: &Path) -> R<semver::Version> {
    let f = root.join("src/host/update/upgrade.rs");
    let text = fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
    let line = text
        .lines()
        .find(|l| l.starts_with("pub const OLDEST_FROM"))
        .ok_or_else(|| format!("{}: no OLDEST_FROM", f.display()))?;
    let nums: Vec<u64> = line
        .split_once('=')
        .map(|(_, v)| v)
        .unwrap_or("")
        .split(|c: char| !c.is_ascii_digit())
        .filter(|n| !n.is_empty())
        .filter_map(|n| n.parse().ok())
        .collect();
    match nums.as_slice() {
        [a, b, c] => Ok(semver::Version::new(*a, *b, *c)),
        _ => Err(format!(
            "{}: OLDEST_FROM does not read: {line}",
            f.display()
        )),
    }
}

pub fn run(root: &Path, keep: bool, from: From) -> R<i32> {
    let work = std::env::temp_dir().join(format!("runyard-skew-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(work.join("bin")).map_err(|e| format!("{}: {e}", work.display()))?;
    fs::create_dir_all(work.join("home")).map_err(|e| format!("{}: {e}", work.display()))?;
    stand_in_ssh(&work)?;

    let new = build(root)?;
    let commit = git(root, &["rev-parse", "HEAD"])?;
    let new_version = version_of(&new)?;
    lay_out(&work, &new, &commit)?;
    println!("skew-test: this commit: {new_version}");

    let this = semver_of(&new_version)?;
    let mut olds = vec![];
    // A host never goes back to an older build, so an older build here is one older than this
    // commit: the newest release, and on a release branch (a patch) also the line's X.Y.0;
    // main's development builds are newer there and skipped.
    if from == From::All || from == From::Oldest {
        let oldest = oldest_from(root)?;
        let tag = format!("v{oldest}");
        let newest = releases_to_start(&api("releases?per_page=100")?, &this);
        if oldest >= this {
            println!(
                "skew-test: the oldest release taken over ({tag}) is not older than this commit; skipped"
            );
        } else if from == From::All && newest.contains(&tag) {
            println!("skew-test: the oldest release taken over ({tag}) is the newest; tried once");
        } else {
            olds.push(download(&work, &tag, &format!("runyard-{tag}-{TARGET}"))?);
        }
    }
    if from == From::All || from == From::Release {
        let releases = releases_to_start(&api("releases?per_page=100")?, &this);
        if releases.is_empty() {
            println!("skew-test: no release is older than this commit; skipped");
        }
        for release in releases {
            olds.push(download(
                &work,
                &release,
                &format!("runyard-{release}-{TARGET}"),
            )?);
        }
    }
    let dev = if from == From::All || from == From::Dev {
        newest_dev()?
    } else {
        None
    };
    match dev {
        Some((tag, c)) if c != commit => {
            let mut old = download(&work, &tag, &format!("runyard-dev-{c}-{TARGET}"))?;
            old.dev = Some(tag);
            if newer(&old, &this)? {
                println!("skew-test: {} is newer than this commit; skipped", old.what);
            } else {
                olds.push(old);
            }
        }
        Some(_) => println!("skew-test: the newest development build is this commit; skipped"),
        None if from != From::All && from != From::Dev => {}
        None => println!("skew-test: no development build is published; skipped"),
    }

    let mut passed = 0;
    for old in &olds {
        let mut r = try_one(root, &work, old, &new, &commit, &new_version, keep);
        // A development build published while this ran takes the place of the one tried, which
        // then cannot install itself (its build is gone): try the newest once.
        if r.is_err()
            && let Some(tag) = &old.dev
            && let Some((now, c)) = newest_dev()?
            && now != *tag
            && c != commit
        {
            println!("skew-test: {now} was published while {tag} was tried; trying {now}");
            let mut next = download(&work, &now, &format!("runyard-dev-{c}-{TARGET}"))?;
            next.dev = Some(now);
            if newer(&next, &this)? {
                println!(
                    "skew-test: {} is newer than this commit; skipped",
                    next.what
                );
                continue;
            }
            r = try_one(root, &work, &next, &new, &commit, &new_version, keep);
        }
        r?;
        passed += 1;
    }
    let _ = fs::remove_dir_all(&work);
    println!("skew-test: {passed} older build(s) synced to this commit");
    Ok(0)
}

fn try_one(
    root: &Path,
    work: &Path,
    old: &Old,
    new: &Path,
    commit: &str,
    new_version: &str,
    keep: bool,
) -> R<()> {
    println!("\nskew-test: a host set up by {}", old.what);
    let r = scenario(root, work, old, new, commit, new_version);
    if keep {
        println!("xtask: container {NAME} kept (docker rm -f {NAME})");
    } else {
        let _ = docker(&["rm", "-f", NAME]);
    }
    r
}

fn scenario(
    root: &Path,
    work: &Path,
    old: &Old,
    new: &Path,
    commit: &str,
    new_version: &str,
) -> R<()> {
    // The older build sets the host up with the Ubuntu archive as it is just then; an archive
    // that fails on its own (a package replaced between the lists and the download) is not what
    // this test measures, so that one failure, and only that, starts the setup over, once.
    let old_version = match set_up_old(root, work, old) {
        Err(e) if e.contains(ARCHIVE_FAILED) => {
            println!(
                "  !!  the Ubuntu archive failed while {} set the host up; trying once more\n{e}",
                old.what
            );
            set_up_old(root, work, old)?
        }
        r => r?,
    };
    println!("  ok  {} set the host up ({old_version})", old.what);
    sync_to_this_commit(work, new, commit, new_version, old)
}

/// What apt says when the archive could not give the packages the lists name.
const ARCHIVE_FAILED: &str = "Unable to fetch some archives";

/// A fresh container, set up as a host by the older build; returns that build's version.
fn set_up_old(root: &Path, work: &Path, old: &Old) -> R<String> {
    start_container(root)?;
    must(
        "useradd -m -s /bin/bash hostadmin && echo 'hostadmin ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/hostadmin \
         && chmod 0440 /etc/sudoers.d/hostadmin",
    )?;
    // GitHub's SSH host keys, asked here with gh's token: without them the host asks
    // api.github.com/meta without one, which GitHub refuses (403) when the CI runners' shared
    // address has used up its limit. A host set up before has them too.
    if let Some(keys) = github_ssh_keys() {
        must(&format!(
            "install -d -m 700 -o hostadmin -g hostadmin ~hostadmin/.ssh && printf '%b' '{keys}' > ~hostadmin/.ssh/known_hosts && chown hostadmin:hostadmin ~hostadmin/.ssh/known_hosts"
        ))?;
    }

    // the older build sets the host up, as on a real host (its doctor may find what a container
    // lacks; what counts is that it installed itself and runs)
    let (_, out) = cli(work, &old.program, &["init", "--host", HOST], false)?;
    print!("{out}");
    let old_version = version_of(&old.program)?;
    // The setup goes on as a unit if the view of it ended early: an older release took systemd
    // re-executing itself in the middle of apt (needrestart) for the end of the update.
    // While systemd re-executes, a running unit can read as inactive for a moment: the setup
    // counts as ended once it has read so for 10 s.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(900);
    let mut gone = 0;
    while gone < 5 && std::time::Instant::now() < end {
        let (_, said) = sh("systemctl is-active runyard-update.service")?;
        if matches!(
            said.trim(),
            "active" | "activating" | "deactivating" | "reloading" | ""
        ) {
            gone = 0;
        } else {
            gone += 1;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let (_, on_host) = sh("runyard --version")?;
    if on_host.trim() != old_version {
        // what the host's own records say about the failed setup
        let (_, log) = sh(
            "tail -n 60 /var/log/runyard/update.out; ls -t /var/log/runyard/bootstrap-*.log | head -1 | xargs -r tail -n 60; journalctl -n 60 --no-pager",
        )?;
        return Err(format!(
            "{} did not install itself: the host runs '{}'\n{log}",
            old.what,
            on_host.trim()
        ));
    }
    master_runs()?;
    Ok(old_version)
}

fn sync_to_this_commit(
    work: &Path,
    new: &Path,
    commit: &str,
    new_version: &str,
    old: &Old,
) -> R<()> {
    // this commit's runyard syncs it to this commit's build
    let fleet = work.join("runyard.toml");
    fs::write(
        &fleet,
        format!("[hosts.{HOST}]\nversion = \"dev@{commit}\"\n"),
    )
    .map_err(|e| format!("{}: {e}", fleet.display()))?;
    let file = fleet.to_string_lossy().to_string();
    let (ok, out) = cli(
        work,
        new,
        &["sync", "--file", &file, "--yes", "--allow-local-build"],
        true,
    )?;
    print!("{out}");
    if !ok {
        return Err(format!(
            "sync from {} to this commit failed (above)",
            old.what
        ));
    }
    let on_host = must("runyard --version")?;
    if on_host.trim() != new_version {
        return Err(format!(
            "after the sync the host runs '{}', not '{new_version}'",
            on_host.trim()
        ));
    }
    master_runs()?;
    println!(
        "  ok  sync brought the host from {} to this commit",
        old.what
    );
    // the last line names the version the host now runs, as sync names a version
    // ("0.22.0-DEV.25 (4ef53f7)"); a newer build is not "going back" (the check's own line, not
    // a commit subject that mentions it)
    let named = format!("{}, as declared", version_name(new_version));
    if !out.contains(&named) || out.contains(" in use, newer than ") {
        return Err(format!(
            "the sync's output does not say '{named}' of the host, or calls the update going back (above)"
        ));
    }
    println!("  ok  the sync says the host runs {new_version}, an update forward");

    let (ok, out) = cli(
        work,
        new,
        &["sync", "--file", &file, "--yes", "--allow-local-build"],
        true,
    )?;
    print!("{out}");
    if !ok || !out.contains("everything is as declared") {
        return Err("a second sync did not find everything as declared (above)".into());
    }
    println!("  ok  a second sync finds everything as declared");
    Ok(())
}

fn master_runs() -> R<()> {
    let (_, out) = sh("systemctl is-active runyard-master.service")?;
    if out.trim() == "active" {
        Ok(())
    } else {
        let (_, log) = sh("journalctl -u runyard-master.service -n 30 --no-pager")?;
        Err(format!("runyard-master is {}:\n{log}", out.trim()))
    }
}

/// ssh to the host: the command runs in the container as `hostadmin`.
fn stand_in_ssh(work: &Path) -> R<()> {
    let ssh = work.join("bin/ssh");
    let body = format!(
        r#"#!/bin/bash
# stand-in ssh of cargo xtask skew-test: ssh [OPTIONS] -- HOST COMMAND
while [ $# -gt 0 ]; do
  case "$1" in
    --) shift; break ;;
    -o) shift 2 ;;
    -*) shift ;;
    *) break ;;
  esac
done
shift
# (docker sets HOME from the user's entry; ssh starts in it)
exec docker exec -i -u hostadmin {NAME} bash -c "cd && $*"
"#
    );
    fs::write(&ssh, body).map_err(|e| format!("{}: {e}", ssh.display()))?;
    let st = Command::new("chmod")
        .args(["755", &ssh.to_string_lossy()])
        .status()
        .map_err(|e| format!("chmod: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err("chmod of the stand-in ssh failed".into())
    }
}

/// Run a runyard as the operator would, with the stand-in ssh; its output and errors together.
fn cli(work: &Path, program: &Path, args: &[&str], testing: bool) -> R<(bool, String)> {
    let path = format!(
        "{}:{}",
        work.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut c = Command::new(program);
    c.args(args)
        .env("PATH", path)
        .env("HOME", work.join("home"))
        .env_remove("RUNYARD_FILE")
        .env_remove("RUNYARD_FLEET")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null());
    if testing {
        c.env("RUNYARD_TESTING", "1").env(
            "RUNYARD_DOWNLOAD_BASE",
            format!("file://{}", work.join("rel").display()),
        );
    }
    let o = c
        .output()
        .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    Ok((o.status.success(), s))
}

/// GitHub's SSH host keys as known_hosts lines, from `gh api meta`; None without gh.
fn github_ssh_keys() -> Option<String> {
    let o = Command::new("gh")
        .args(["api", "meta", "--jq", ".ssh_keys[]"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let keys: String = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|k| k.starts_with("ssh-") || k.starts_with("ecdsa-"))
        .filter(|k| {
            k.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=- @.".contains(c))
        })
        .map(|k| format!("github.com {k}\n"))
        .collect();
    (o.status.success() && !keys.is_empty()).then_some(keys)
}

fn version_of(program: &Path) -> R<String> {
    let o = Command::new(program)
        .arg("--version")
        .output()
        .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn git(root: &Path, args: &[&str]) -> R<String> {
    let o = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !o.status.success() {
        return Err(format!("git {}: failed", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The development build of this commit, laid out as GitHub publishes one.
fn lay_out(work: &Path, program: &Path, commit: &str) -> R<()> {
    let name = format!("runyard-dev-{commit}-{TARGET}");
    let tag = format!("dev-{}", commit.get(..12).unwrap_or(commit));
    let rel = work.join("rel");
    let stage = work.join("stage").join(&name);
    let dir = rel.join("download").join(&tag);
    for d in [&stage, &dir] {
        fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    fs::copy(program, stage.join("runyard")).map_err(|e| format!("copy: {e}"))?;
    fs::write(rel.join("dev-latest"), format!("{tag}\n"))
        .map_err(|e| format!("dev-latest: {e}"))?;
    let st = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "tar -C {} -czf {name}.tar.gz {name} && sha256sum {name}.tar.gz > SHA256SUMS",
            work.join("stage").display()
        ))
        .current_dir(&dir)
        .status()
        .map_err(|e| format!("tar: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err("could not pack this commit's build".into())
    }
}

fn curl(url: &str, api: bool) -> R<Vec<u8>> {
    let mut c = Command::new("curl");
    c.args(["-fsSL", "--retry", "3"]);
    if api {
        c.args(["-H", "Accept: application/vnd.github+json"]);
        if let Ok(t) = std::env::var("GH_TOKEN") {
            c.args(["-H", &format!("Authorization: Bearer {t}")]);
        }
    }
    let o = c
        .arg(url)
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        Err(format!(
            "could not download {url}: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

fn api(path: &str) -> R<serde_json::Value> {
    let body = curl(&format!("https://api.github.com/repos/{REPO}/{path}"), true)?;
    serde_json::from_slice(&body)
        .map_err(|e| format!("GitHub's answer to {path} does not read: {e}"))
}

/// The version in `runyard --version`'s line ("runyard 0.21.1 (6959c65, dev build)").
fn semver_of(line: &str) -> R<semver::Version> {
    line.split_whitespace()
        .nth(1)
        .and_then(|v| semver::Version::parse(v).ok())
        .ok_or_else(|| format!("no version in {line:?}"))
}

/// Whether an older build is in fact newer than this commit (main's builds, seen from a release
/// branch): a host would refuse to go back to this commit.
fn newer(old: &Old, this: &semver::Version) -> R<bool> {
    Ok(semver_of(&version_of(&old.program)?)? > *this)
}

/// The releases (not pre-releases) a host is set up by before this commit syncs it: the newest
/// one older than `this`, and for a patch (X.Y.Z, Z > 0) also X.Y.0, the first of its line.
fn releases_to_start(list: &serde_json::Value, this: &semver::Version) -> Vec<String> {
    let older: Vec<(semver::Version, String)> = list
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    let t = r.get("tag_name")?.as_str()?;
                    let pre = r.get("prerelease")?.as_bool()?;
                    let draft = r.get("draft").and_then(|d| d.as_bool()).unwrap_or(false);
                    let v = semver::Version::parse(t.strip_prefix('v')?).ok()?;
                    (!pre && !draft && v < *this).then(|| (v, t.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = vec![];
    if this.patch > 0
        && let Some((_, t)) = older
            .iter()
            .find(|(v, _)| v.major == this.major && v.minor == this.minor && v.patch == 0)
    {
        out.push(t.clone());
    }
    if let Some((_, t)) = older.iter().max()
        && !out.contains(t)
    {
        out.push(t.clone());
    }
    out
}

/// The newest development build: its tag and commit.
fn newest_dev() -> R<Option<(String, String)>> {
    let list = api("releases?per_page=30")?;
    // the highest version in the title: GitHub's order of the list is not by age
    let tag = list.as_array().and_then(|a| {
        a.iter()
            .filter_map(|r| {
                let t = r.get("tag_name")?.as_str()?;
                let pre = r.get("prerelease")?.as_bool()?;
                let draft = r.get("draft").and_then(|d| d.as_bool()).unwrap_or(false);
                let version = r
                    .get("name")
                    .and_then(|n| n.as_str())
                    .and_then(|n| semver::Version::parse(n).ok());
                (pre && !draft && t.starts_with("dev-")).then(|| (version, t.to_string()))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, t)| t)
    });
    let Some(tag) = tag else { return Ok(None) };
    let sums = curl(
        &format!("https://github.com/{REPO}/releases/download/{tag}/SHA256SUMS"),
        false,
    )?;
    let commit = String::from_utf8_lossy(&sums).lines().find_map(|l| {
        l.split_whitespace()
            .nth(1)?
            .trim_start_matches('*')
            .strip_prefix("runyard-dev-")?
            .strip_suffix(&format!("-{TARGET}.tar.gz"))
            .map(str::to_string)
    });
    Ok(commit.map(|c| (tag, c)))
}

/// An older build's program, checked against its SHA256SUMS.
fn download(work: &Path, tag: &str, name: &str) -> R<Old> {
    let base = format!("https://github.com/{REPO}/releases/download/{tag}");
    let sums = String::from_utf8_lossy(&curl(&format!("{base}/SHA256SUMS"), false)?).into_owned();
    let archive = format!("{name}.tar.gz");
    let want = sums
        .lines()
        .find_map(|l| {
            let mut w = l.split_whitespace();
            let sum = w.next()?;
            (w.next()?.trim_start_matches('*') == archive).then(|| sum.to_string())
        })
        .ok_or_else(|| format!("SHA256SUMS of {tag} lists no {archive}"))?;
    let dir = work.join("old").join(tag);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let bytes = curl(&format!("{base}/{archive}"), false)?;
    let path = dir.join(&archive);
    fs::write(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let st = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "echo '{want}  {archive}' | sha256sum -c --quiet && tar -xzf {archive}"
        ))
        .current_dir(&dir)
        .status()
        .map_err(|e| format!("sha256sum: {e}"))?;
    if !st.success() {
        return Err(format!("{archive} does not match SHA256SUMS of {tag}"));
    }
    Ok(Old {
        what: tag.to_string(),
        program: dir.join(name).join("runyard"),
        dev: None,
    })
}

/// A version as sync names it (builds::version_name): "runyard 0.22.0-DEV.25 (4ef53f7, dev
/// build)" is "0.22.0-DEV.25 (4ef53f7)".
fn version_name(says: &str) -> String {
    let v = says.trim();
    let v = v.strip_prefix("runyard ").unwrap_or(v);
    match v.split_once(' ') {
        Some((ver, rest)) if ver.contains("-DEV") => {
            format!("{ver} {}", rest.replace(", dev build)", ")"))
        }
        _ => v.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_release_taken_over_is_read_from_the_program() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let v = oldest_from(&root).unwrap();
        assert!(v.major == 0 && v.minor >= 20, "{v}");
    }

    #[test]
    fn a_version_is_named_as_sync_names_it() {
        assert_eq!(
            version_name("runyard 0.22.0-DEV.25 (4ef53f7, dev build)"),
            "0.22.0-DEV.25 (4ef53f7)"
        );
        assert_eq!(version_name("runyard 0.21.1 (f4dfa27)"), "0.21.1 (f4dfa27)");
    }

    #[test]
    fn a_patch_starts_from_its_line_s_first_release_and_the_newest_older_one() {
        let list = serde_json::json!([
            {"tag_name": "dev-a430a12b6f4b", "prerelease": true, "draft": false},
            {"tag_name": "v0.22.0", "prerelease": false, "draft": false},
            {"tag_name": "v0.21.2", "prerelease": false, "draft": false},
            {"tag_name": "v0.21.1", "prerelease": false, "draft": false},
            {"tag_name": "v0.21.0", "prerelease": false, "draft": false},
            {"tag_name": "v0.21.3", "prerelease": false, "draft": true},
        ]);
        let v = |s: &str| semver::Version::parse(s).unwrap();
        let starts = |s: &str| releases_to_start(&list, &v(s));
        // a patch on release-0.21: the line's first release and the patch before it
        assert_eq!(starts("0.21.3-DEV"), ["v0.21.0", "v0.21.2"]);
        assert_eq!(starts("0.21.3"), ["v0.21.0", "v0.21.2"]);
        assert_eq!(starts("0.21.1"), ["v0.21.0"]);
        // main: the newest release
        assert_eq!(starts("0.23.0-DEV.3"), ["v0.22.0"]);
        assert!(starts("0.20.0").is_empty());
    }

    #[test]
    fn the_version_is_read_from_the_version_line() {
        let v = semver_of("runyard 0.22.0-DEV.11 (a430a12, dev build)").unwrap();
        assert!(v > semver_of("runyard 0.21.1 (6959c65, dev build)").unwrap());
        assert!(semver_of("runyard").is_err());
    }
}
