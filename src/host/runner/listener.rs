//! Runners that systemd starts directly (0.18): the unit runs `bin/Runner.Listener` itself, with
//! no runsvc.sh and no node process in between, and runyard keeps the runner's version.
//!
//! actions/runner updates itself by downloading a new version, starting a script that swaps its
//! files, and exiting; the script outlives the listener. Under a unit that runs the listener
//! directly, systemd stops that script with the listener (KillMode=control-group), so a runner is
//! started directly only if it was registered with `--disableupdate`, which tells GitHub not to
//! send it updates. Which runners were registered that way is in their root-owned record
//! (/etc/runyard/instances/<key>.json: "start": "direct", "runner_version"), never read from the
//! runner's directory (any job can change that). A record without it is of a runner registered
//! before 0.18: a sync registers it again (src/cli/admin.rs).
//!
//! GitHub refuses runners that are too old: a new version must be installed within 30 days, and
//! after a critical update at once (the listener then exits with 7). So `runyard-runner-update`
//! (hourly) asks GitHub for the latest actions/runner, downloads it once into /opt/runyard/dist,
//! checks it against the SHA-256 that GitHub publishes with the asset, and swaps the files of
//! each idle runner (as the runner's own user; root never writes in its directory). The first
//! runner swapped is a canary: it is started and must stay up; if it does not, it goes back to
//! its old files, the version is marked bad and no other runner gets it.
//!
//!   /var/lib/runyard/runner/target   the version new and swapped runners get (and its SHA-256)
//!   /var/lib/runyard/runner/bad      versions a canary failed with

use crate::host::{Out, Paths, mkdir_mode, write_atomic};
use crate::sys;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// How a runner's unit starts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Registered before 0.18, without --disableupdate: a sync registers it again.
    Old,
    /// bin/Runner.Listener under systemd; registered with --disableupdate, kept by runyard.
    Direct,
}

/// An actions/runner version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    /// "2.339.0" or "v2.339.0".
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let mut it = s.split('.');
        let mut n = || -> Option<u32> {
            let x = it.next()?;
            (!x.is_empty() && x.chars().all(|c| c.is_ascii_digit()))
                .then(|| x.parse().ok())
                .flatten()
        };
        let v = Version(n()?, n()?, n()?);
        it.next().is_none().then_some(v)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// A version and the SHA-256 of its linux-x64 tarball.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub version: Version,
    pub sha256: String,
}

fn valid_sha(s: &str) -> bool {
    s.len() == 64
        && s.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// What the record of a runner says about how it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub start: Start,
    pub version: Option<Version>,
}

pub fn record_path(p: &Paths, inst: &str) -> PathBuf {
    p.records.join(format!("{inst}.json"))
}

/// From the text of a record.
pub fn parse_info(text: &str) -> Info {
    let v: serde_json::Value = serde_json::from_str(text).unwrap_or(serde_json::Value::Null);
    let start = match v.get("start").and_then(|s| s.as_str()) {
        Some("direct") => Start::Direct,
        _ => Start::Old,
    };
    let version = v
        .get("runner_version")
        .and_then(|s| s.as_str())
        .and_then(Version::parse);
    Info { start, version }
}

pub fn info(p: &Paths, inst: &str) -> Info {
    parse_info(&fs::read_to_string(record_path(p, inst)).unwrap_or_default())
}

/// Record how `inst` starts and its version, keeping the rest of the record.
pub fn set_info(p: &Paths, inst: &str, start: Start, version: Version) -> Result<(), String> {
    let path = record_path(p, inst);
    let mut v: serde_json::Value = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({ "instance": inst }));
    if let Some(o) = v.as_object_mut() {
        o.insert(
            "start".into(),
            match start {
                Start::Direct => "direct",
                Start::Old => "old",
            }
            .into(),
        );
        o.insert("runner_version".into(), version.to_string().into());
    }
    mkdir_mode(&p.records, 0o755).map_err(|e| e.to_string())?;
    write_atomic(&path, format!("{v:#}\n").as_bytes(), 0o644)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The PATH of a directly started runner (runsvc.sh took it from .path, a file in the runner's
/// directory; root does not read that directory).
pub const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin";

/// The [Service] lines that start a runner directly, as the upstream service wrapper does
/// (actions/runner src/Misc/layoutbin/RunnerService.js, checked 2026-12-12): SIGINT to stop
/// (the wrapper turns SIGTERM into SIGINT); no restart after 1 (terminated), 5 (session conflict)
/// or 7 (version deprecated: runner-update installs a newer one).
///
/// One job per start (`run --once`): the listener takes one job, leaves any other job request for
/// another runner (src/Runner.Listener/Runner.cs: `skipMessageDeletion` once its job is received)
/// and ends with 0 when the job is done. systemd then starts it again after 5 seconds, and every
/// start passes the seat check (ExecCondition): during an update or OS maintenance it is refused,
/// so a drain never sees a runner take a next job (0.19 runners took one in the moment between
/// the end of a job and the drain's next look, seen on a host with a busy queue). The seat, the
/// share of memory and the thread count are also decided for each job. A stop by systemctl is
/// never followed by a restart.
///
/// The runner's directory is read-only to the listener and its jobs (registration and the
/// runner's updates happen outside the unit): what a job leaves there cannot change the next
/// one. Only `_diag` (the listener's and the worker's logs, and the hooks' notes) stays
/// writable. The listener otherwise writes there only when GitHub asks it to move its settings
/// (`.runner`, `*_migrated`, src/Runner.Listener/RunnerConfigUpdater.cs); it catches the
/// failure and goes on with the settings it has.
pub fn direct_service_lines(runner_dir: &Path) -> String {
    let d = runner_dir.display();
    format!(
        "ExecStart={d}/bin/Runner.Listener run --startuptype service --once\nEnvironment=PATH={PATH}\nKillSignal=SIGINT\nRestart=always\nRestartSec=5s\nRestartPreventExitStatus=1 5 7\nReadOnlyPaths={d}\nReadWritePaths=-{d}/_diag\n",
    )
}

/// The lines of a runner's .env that runyard writes: the hooks, and the language.
pub const ENV_LINES: [&str; 3] = [
    "ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh",
    "ACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh",
    "LANG=C.UTF-8",
];

/// The variables actions/runner's env.sh copies into .env when a runner is registered
/// (src/Misc/layoutroot/env.sh), without those that load code into every process.
const ENV_KEYS: [&str; 9] = [
    "LANG",
    "JAVA_HOME",
    "ANT_HOME",
    "M2_HOME",
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "GRADLE_HOME",
    "NVM_BIN",
    "NVM_PATH",
];

/// Is a runner's .env as registration left it? It is read by the listener at its start and
/// passed to every job, so a line a job added would reach the jobs after it: any other variable,
/// or a hook other than runyard's, is refused (the runner is not started).
pub fn env_intact(env: &str) -> Result<(), String> {
    for line in env.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let key = line.split_once('=').map_or(line, |(k, _)| k).trim();
        let ok = if key.starts_with("ACTIONS_RUNNER_HOOK_") {
            ENV_LINES.contains(&line)
        } else {
            ENV_KEYS.contains(&key)
        };
        if !ok {
            return Err(format!(
                "its .env sets {key}, which runyard does not set there"
            ));
        }
    }
    for want in &ENV_LINES[..2] {
        if !env.lines().any(|l| l.trim() == *want) {
            return Err(format!("its .env lacks {want}"));
        }
    }
    Ok(())
}

/// The [Unit] lines of a directly started runner. Each job is a start (run --once), and a start
/// with its job takes 10 s or more (5 s to restart, the listener's session, the job), so 60 starts
/// within 10 minutes are a listener that fails at once, as RunnerService.js's 10 were.
pub const DIRECT_UNIT_LINES: &str = "StartLimitIntervalSec=10min\nStartLimitBurst=60\n";

// ---- versions on this host --------------------------------------------------------------------

fn state_dir(p: &Paths) -> PathBuf {
    p.var_lib.join("runner")
}

fn target_file(p: &Paths) -> PathBuf {
    state_dir(p).join("target")
}

fn bad_file(p: &Paths) -> PathBuf {
    state_dir(p).join("bad")
}

/// The tarball of `v` in the host's download directory.
pub fn tarball(p: &Paths, v: Version) -> PathBuf {
    p.opt
        .join("dist")
        .join(format!("actions-runner-linux-x64-{v}.tar.gz"))
}

/// runner.lock of this release.
pub fn pinned() -> Result<Pick, String> {
    let (v, sha) = crate::host::embedded::runner_lock()?;
    let version = Version::parse(&v).ok_or("runner.lock: invalid RUNNER_VERSION")?;
    Ok(Pick {
        version,
        sha256: sha,
    })
}

/// Parse the target file (VERSION=, SHA256=).
pub fn parse_target(text: &str) -> Option<Pick> {
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()))
    };
    let version = Version::parse(&get("VERSION=")?)?;
    let sha256 = get("SHA256=")?;
    valid_sha(&sha256).then_some(Pick { version, sha256 })
}

/// The version runners get here: the newest of runner.lock and what runner-update downloaded,
/// unless a canary failed with it.
pub fn target(p: &Paths) -> Result<Pick, String> {
    let pin = pinned()?;
    let got = fs::read_to_string(target_file(p))
        .ok()
        .and_then(|t| parse_target(&t));
    Ok(match got {
        Some(t)
            if t.version > pin.version
                && tarball(p, t.version).is_file()
                && !bad(p).contains(&t.version) =>
        {
            t
        }
        _ => pin,
    })
}

fn write_target(p: &Paths, t: &Pick) -> Result<(), String> {
    mkdir_mode(&state_dir(p), 0o755).map_err(|e| e.to_string())?;
    write_atomic(
        &target_file(p),
        format!("VERSION={}\nSHA256={}\n", t.version, t.sha256).as_bytes(),
        0o644,
    )
    .map_err(|e| e.to_string())
}

fn bad(p: &Paths) -> Vec<Version> {
    fs::read_to_string(bad_file(p))
        .unwrap_or_default()
        .lines()
        .filter_map(Version::parse)
        .collect()
}

fn mark_bad(p: &Paths, v: Version) {
    let _ = mkdir_mode(&state_dir(p), 0o755);
    crate::host::update::steps::append(&bad_file(p), &v.to_string());
}

/// The latest release in GitHub's answer for actions/runner: its version and the SHA-256 GitHub
/// publishes with the linux-x64 tarball (the asset's "digest").
pub fn parse_release(json: &str) -> Result<Pick, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("not a release: {e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or("the release has no tag_name")?;
    let version = Version::parse(tag).ok_or_else(|| format!("unexpected tag {tag}"))?;
    let name = format!("actions-runner-linux-x64-{version}.tar.gz");
    let asset = v
        .get("assets")
        .and_then(|a| a.as_array())
        .and_then(|a| {
            a.iter()
                .find(|x| x.get("name").and_then(|n| n.as_str()) == Some(name.as_str()))
        })
        .ok_or_else(|| format!("the release {tag} has no {name}"))?;
    let digest = asset
        .get("digest")
        .and_then(|d| d.as_str())
        .ok_or_else(|| format!("GitHub gave no SHA-256 for {name}"))?;
    let sha256 = digest
        .strip_prefix("sha256:")
        .filter(|s| valid_sha(s))
        .ok_or_else(|| format!("unexpected digest of {name}: {digest}"))?
        .to_string();
    Ok(Pick { version, sha256 })
}

/// Which runners to swap to `to`, the canary first: (instance, unit, online), only runners that
/// start directly and have an older version. A runner that is online can be tested at once, so
/// online runners come first.
pub fn order(runners: &[(String, String, Info, bool)], to: Version) -> Vec<(String, String, bool)> {
    let mut v: Vec<(String, String, bool)> = runners
        .iter()
        .filter(|(_, _, i, _)| i.start == Start::Direct && i.version.is_none_or(|x| x < to))
        .map(|(n, u, _, on)| (n.clone(), u.clone(), *on))
        .collect();
    v.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    v
}

// ---- as the runner's own user ----------------------------------------------------------------

const NEXT: &str = ".runyard-next";
const PREV: &str = ".runyard-prev";

/// `host swap-runner`, as the runner's user: unpack `tarball` (checked against `sha256`) next to
/// the runner and move its files in, keeping the old ones in .runyard-prev for `--back`. The
/// registration (.runner, .credentials) and .env are not in the tarball and stay.
pub fn swap(version: &str, sha256: &str) -> Result<i32, String> {
    let rd = own_runner_dir()?;
    let v = Version::parse(version).ok_or("--version must look like 2.339.0")?;
    if !valid_sha(sha256) {
        return Err("--sha256 must be 64 lowercase hex digits".into());
    }
    let tb = tarball(&Paths::get(), v);
    super::instances::verify_sha256(&tb, sha256)?;
    let next = rd.join(NEXT);
    let prev = rd.join(PREV);
    for d in [&next, &prev] {
        if d.exists() {
            fs::remove_dir_all(d).map_err(|e| format!("cannot clear {}: {e}", d.display()))?;
        }
        fs::create_dir(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let st = Command::new("tar")
        .args(["-xzf"])
        .arg(&tb)
        .arg("-C")
        .arg(&next)
        .status()
        .map_err(|e| format!("cannot run tar: {e}"))?;
    if !st.success() {
        return Err(format!("unpacking {} failed ({st})", tb.display()));
    }
    let mut names: Vec<String> = fs::read_dir(&next)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            ![".runner", ".credentials", ".credentials_rsaparams", ".env"].contains(&n.as_str())
        })
        .collect();
    names.sort();
    if !names.iter().any(|n| n == "bin") {
        return Err(format!("{} has no bin/", tb.display()));
    }
    fs::write(prev.join(".moved"), names.join("\n") + "\n").map_err(|e| e.to_string())?;
    for n in &names {
        let cur = rd.join(n);
        if cur.symlink_metadata().is_ok() {
            fs::rename(&cur, prev.join(n)).map_err(|e| format!("cannot move {n}: {e}"))?;
        }
        fs::rename(next.join(n), &cur).map_err(|e| format!("cannot move in {n}: {e}"))?;
    }
    let _ = fs::remove_dir_all(&next);
    crate::host::say(&format!(
        "runyard: actions/runner {v} in place (the previous files are in {PREV})"
    ));
    Ok(0)
}

/// `host swap-runner --back`: the files before the last swap again.
pub fn swap_back() -> Result<i32, String> {
    let rd = own_runner_dir()?;
    let prev = rd.join(PREV);
    let names = fs::read_to_string(prev.join(".moved"))
        .map_err(|_| format!("nothing to go back to ({PREV}/.moved missing)"))?;
    for n in names
        .lines()
        .filter(|n| !n.is_empty() && !n.contains('/') && *n != "..")
    {
        let cur = rd.join(n);
        let old = prev.join(n);
        if cur.symlink_metadata().is_ok() {
            if cur.is_dir() && !cur.is_symlink() {
                fs::remove_dir_all(&cur)
            } else {
                fs::remove_file(&cur)
            }
            .map_err(|e| format!("cannot remove {n}: {e}"))?;
        }
        if old.symlink_metadata().is_ok() {
            fs::rename(&old, &cur).map_err(|e| format!("cannot move back {n}: {e}"))?;
        }
    }
    let _ = fs::remove_dir_all(&prev);
    crate::host::say("runyard: the runner's previous files are back");
    Ok(0)
}

fn own_runner_dir() -> Result<PathBuf, String> {
    let me = crate::host::clerk::hooks::user_name().ok_or("cannot determine the current user")?;
    if crate::instance::instance_of_user(&me).is_none() {
        return Err(format!(
            "must run as a runner user of runyard (current: {me})"
        ));
    }
    let home = crate::host::clerk::hooks::passwd_home(&me).ok_or("no home directory in passwd")?;
    Ok(home.join("actions-runner"))
}

// ---- as root: runyard-runner-update -----------------------------------------------------------

/// Ask GitHub for the latest actions/runner: with a read token of this host if there is one (the
/// API allows 60 requests an hour per address without one, and a university's addresses are
/// shared), else without.
fn latest_release() -> Result<String, String> {
    let dir = crate::host::master::demand::tokens_dir();
    let path = "/repos/actions/runner/releases/latest";
    if let Some(owner) = crate::host::master::demand::token_owners(&dir).first() {
        let api = crate::host::master::demand::Curl {
            dir: dir.clone(),
            until: None,
            memo: None,
        };
        use crate::host::master::demand::Api;
        return api
            .get(owner, path)
            .map(|v| v.to_string())
            .map_err(|e| e.to_string());
    }
    let base = crate::host::test_env("RUNYARD_GITHUB_API")
        .unwrap_or_else(|| "https://api.github.com".into());
    let o = sys::capture(
        "curl",
        &[
            "-fsS",
            "--max-time",
            "20",
            "--retry",
            "3",
            "-H",
            "Accept: application/vnd.github+json",
            &format!("{base}{path}"),
        ],
    );
    if o.ok {
        Ok(o.stdout)
    } else {
        Err(format!("cannot ask GitHub: {}", o.stderr.trim()))
    }
}

/// Download `t` into /opt/runyard/dist unless it is there, and check it.
fn fetch(p: &Paths, t: &Pick, out: &mut dyn Out) -> Result<(), String> {
    let tb = tarball(p, t.version);
    if !tb.is_file() {
        mkdir_mode(&p.opt.join("dist"), 0o755).map_err(|e| e.to_string())?;
        let part = PathBuf::from(format!("{}.part", tb.display()));
        let v = t.version;
        let url = format!(
            "https://github.com/actions/runner/releases/download/v{v}/actions-runner-linux-x64-{v}.tar.gz"
        );
        out.line(&format!("downloading actions/runner {v}"));
        let o = Command::new("curl")
            .args(["-fsSL", "--retry", "5", "--retry-all-errors", "-o"])
            .arg(&part)
            .arg(&url)
            .output()
            .map_err(|e| format!("cannot run curl: {e}"))?;
        if !o.status.success() {
            let _ = fs::remove_file(&part);
            return Err(format!(
                "downloading {url} failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        fs::rename(&part, &tb).map_err(|e| e.to_string())?;
    }
    if let Err(e) = super::instances::verify_sha256(&tb, &t.sha256) {
        let _ = fs::remove_file(&tb);
        return Err(format!(
            "{e} (GitHub's digest {}); deleted the download",
            t.sha256
        ));
    }
    let _ = sys::capture("chmod", &["0644", &tb.display().to_string()]);
    Ok(())
}

/// Every runner unit with its instance, record and whether it is online now.
fn runners(p: &Paths) -> Vec<(String, String, Info, bool)> {
    let Ok(root) = super::instances::runner_root(p) else {
        return vec![];
    };
    let Ok(rd) = fs::read_dir(&p.records) else {
        return vec![];
    };
    let mut v = vec![];
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some(inst) = n.strip_suffix(".json") else {
            continue;
        };
        if !crate::target::valid_instance(inst) {
            continue;
        }
        let Some(unit) = super::instances::unit(p, &root, inst) else {
            continue;
        };
        let online = sys::capture("systemctl", &["is-active", "-q", &unit]).ok;
        v.push((inst.to_string(), unit, info(p, inst), online));
    }
    v
}

fn restarts(unit: &str) -> u64 {
    sys::capture("systemctl", &["show", "-p", "NRestarts", "--value", unit])
        .stdout
        .trim()
        .parse()
        .unwrap_or(0)
}

/// After a start: the unit stays active, without a restart, for `secs`.
fn stays_up(unit: &str, secs: f64) -> bool {
    let n0 = restarts(unit);
    let until = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(500));
        let active = sys::capture("systemctl", &["is-active", "-q", unit]).ok;
        if !active || restarts(unit) != n0 {
            return false;
        }
    }
    true
}

pub enum Swapped {
    Done,
    Busy,
    Failed(String),
}

/// Swap one runner to `t`. The caller holds the lock of runyard-master (runyard-master starts no runner
/// meanwhile). `test`: start it and require it to stay up; it goes back to its files if not.
fn swap_one(
    p: &Paths,
    inst: &str,
    unit: &str,
    from: Option<Version>,
    t: &Pick,
    test: bool,
    out: &mut dyn Out,
) -> Swapped {
    let online = sys::capture("systemctl", &["is-active", "-q", unit]).ok;
    if online && !crate::host::master::drain::stop_idle_single(p, unit, out) {
        return Swapped::Busy;
    }
    let v = t.version.to_string();
    if let Err(e) = super::instances::as_runner(
        inst,
        &["swap-runner", "--version", &v, "--sha256", &t.sha256],
    ) {
        if online {
            let _ = sys::capture("systemctl", &["start", unit]);
        }
        return Swapped::Failed(e);
    }
    if let Err(e) = set_info(p, inst, Start::Direct, t.version) {
        return Swapped::Failed(e);
    }
    if !(online || test) {
        return Swapped::Done;
    }
    let _ = sys::capture("systemctl", &["start", unit]);
    if !test || stays_up(unit, crate::host::secs_or("RUNYARD_FOLLOW_TEST", 30.0)) {
        return Swapped::Done;
    }
    let _ = sys::capture("systemctl", &["stop", unit]);
    let back = super::instances::as_runner(inst, &["swap-runner", "--back"]);
    if let Some(f) = from {
        let _ = set_info(p, inst, Start::Direct, f);
    }
    let _ = sys::capture("systemctl", &["reset-failed", unit]);
    if online {
        let _ = sys::capture("systemctl", &["start", unit]);
    }
    Swapped::Failed(match back {
        Ok(()) => {
            format!("{unit} did not stay up with actions/runner {v}; it has its old files again")
        }
        Err(e) => {
            format!("{unit} did not stay up with actions/runner {v}, and going back failed: {e}")
        }
    })
}

pub struct FollowOpts {
    /// A release answer to use instead of asking GitHub (tests).
    pub release: Option<PathBuf>,
}

/// `host runner-update` (runyard-runner-update.timer, hourly).
pub fn follow(o: &FollowOpts) -> i32 {
    let p = Paths::get();
    let mut out = crate::host::Stdout;
    match follow_in(&p, o, &mut out) {
        Ok(()) => 0,
        Err(e) => {
            out.line(&e);
            1
        }
    }
}

fn follow_in(p: &Paths, o: &FollowOpts, out: &mut dyn Out) -> Result<(), String> {
    if crate::host::master::maintenance(p) {
        out.line("an update or OS maintenance runs; checking again next hour");
        return Ok(());
    }
    let answer = match &o.release {
        Some(f) => fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?,
        None => latest_release()?,
    };
    let latest = parse_release(&answer)?;
    let mut t = target(p)?;
    let before = t.clone();
    if latest.version > t.version {
        if bad(p).contains(&latest.version) {
            out.line(&format!(
                "actions/runner {} is out, but a runner here did not stay up with it; staying on {}",
                latest.version, t.version
            ));
        } else {
            fetch(p, &latest, out)?;
            write_target(p, &latest)?;
            out.line(&format!(
                "actions/runner {} is out (SHA-256 checked); runners move to it when idle",
                latest.version
            ));
            t = latest;
        }
    }
    let Some(_l) = crate::host::master::lock(p, true) else {
        return Err("cannot take the lock of runyard-master".into());
    };
    let all = runners(p);
    let todo = order(&all, t.version);
    if todo.is_empty() {
        return Ok(());
    }
    // The canary: unless a runner here already runs this version.
    let mut proven = all
        .iter()
        .any(|(_, _, i, _)| i.start == Start::Direct && i.version == Some(t.version));
    let mut busy = 0;
    for (inst, unit, online) in todo {
        if !proven && !online {
            // a runner on standby cannot be tried out; wait for one that is online
            continue;
        }
        let from = all
            .iter()
            .find(|(n, ..)| n == &inst)
            .and_then(|(_, _, i, _)| i.version);
        match swap_one(p, &inst, &unit, from, &t, !proven, out) {
            Swapped::Done => {
                out.line(&format!(
                    "{}: actions/runner {}{}",
                    crate::instance::display_of(&inst),
                    t.version,
                    if proven {
                        ""
                    } else {
                        " (tried out: it stays up)"
                    }
                ));
                proven = true;
            }
            Swapped::Busy => busy += 1,
            Swapped::Failed(e) => {
                mark_bad(p, t.version);
                let _ = write_target(p, &before);
                return Err(format!(
                    "{e}. actions/runner {} is not used here; runners stay on their version",
                    t.version
                ));
            }
        }
    }
    if busy > 0 {
        out.line(&format!(
            "{busy} runner(s) were running a job; they move when idle (next hour)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599";

    #[test]
    fn versions() {
        assert_eq!(Version::parse("v2.339.0"), Some(Version(2, 339, 0)));
        assert_eq!(Version::parse("2.340.1"), Some(Version(2, 340, 1)));
        assert!(Version(2, 340, 0) > Version(2, 339, 9));
        for bad in ["", "2.339", "2.339.0.1", "2.x.0", "v", "2..0", " 2.3.4-rc"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert_eq!(Version(2, 339, 0).to_string(), "2.339.0");
    }

    #[test]
    fn release_answer() {
        let j = format!(
            r#"{{"tag_name": "v2.340.0", "assets": [
                {{"name": "actions-runner-osx-arm64-2.340.0.tar.gz", "digest": "sha256:{SHA}"}},
                {{"name": "actions-runner-linux-x64-2.340.0.tar.gz", "digest": "sha256:{SHA}"}}]}}"#
        );
        assert_eq!(
            parse_release(&j),
            Ok(Pick {
                version: Version(2, 340, 0),
                sha256: SHA.into()
            })
        );
        // no digest, a wrong digest, no asset: refused, never taken on trust
        assert!(parse_release(r#"{"tag_name": "v2.340.0", "assets": [{"name": "actions-runner-linux-x64-2.340.0.tar.gz"}]}"#).is_err());
        assert!(parse_release(r#"{"tag_name": "v2.340.0", "assets": [{"name": "actions-runner-linux-x64-2.340.0.tar.gz", "digest": "sha256:abc"}]}"#).is_err());
        assert!(parse_release(r#"{"tag_name": "v2.340.0", "assets": []}"#).is_err());
        assert!(parse_release(r#"{"tag_name": "latest", "assets": []}"#).is_err());
    }

    #[test]
    fn records() {
        assert_eq!(
            parse_info(r#"{"instance": "a.b.1", "url": "https://github.com/a/b"}"#),
            Info {
                start: Start::Old,
                version: None
            }
        );
        assert_eq!(
            parse_info(r#"{"start": "direct", "runner_version": "2.339.0"}"#),
            Info {
                start: Start::Direct,
                version: Some(Version(2, 339, 0))
            }
        );
        assert_eq!(parse_info("nope").start, Start::Old);
    }

    #[test]
    fn target_file_text() {
        assert_eq!(
            parse_target(&format!("VERSION=2.340.0\nSHA256={SHA}\n")),
            Some(Pick {
                version: Version(2, 340, 0),
                sha256: SHA.into()
            })
        );
        assert_eq!(parse_target("VERSION=2.340.0\nSHA256=xyz\n"), None);
        assert_eq!(parse_target(""), None);
    }

    #[test]
    fn swap_order_tries_an_online_runner_first() {
        let d = |v: Option<Version>| Info {
            start: Start::Direct,
            version: v,
        };
        let old = Some(Version(2, 339, 0));
        let new = Version(2, 340, 0);
        let rs = vec![
            ("a.b.1".to_string(), "u1".to_string(), d(old), false),
            ("a.b.2".to_string(), "u2".to_string(), d(old), true),
            ("a.b.3".to_string(), "u3".to_string(), d(Some(new)), true),
            (
                "a.b.4".to_string(),
                "u4".to_string(),
                Info {
                    start: Start::Old,
                    version: None,
                },
                true,
            ),
        ];
        let o = order(&rs, new);
        // done ones and self-updating ones are left alone
        assert_eq!(
            o,
            vec![
                ("a.b.2".to_string(), "u2".to_string(), true),
                ("a.b.1".to_string(), "u1".to_string(), false)
            ]
        );
    }

    #[test]
    fn direct_unit_lines() {
        let s = direct_service_lines(Path::new("/srv/runyard/a.b.1/actions-runner"));
        assert!(s.contains(
            "ExecStart=/srv/runyard/a.b.1/actions-runner/bin/Runner.Listener run --startuptype service --once\n"
        ));
        assert!(s.contains("Restart=always\n"));
        assert!(s.contains("KillSignal=SIGINT\n"));
        assert!(s.contains("RestartPreventExitStatus=1 5 7\n"));
        assert!(s.contains("ReadOnlyPaths=/srv/runyard/a.b.1/actions-runner\n"));
        assert!(s.contains("ReadWritePaths=-/srv/runyard/a.b.1/actions-runner/_diag\n"));
        assert!(!s.contains("runsvc"));
    }

    #[test]
    fn a_runners_env_is_as_registration_left_it() {
        let good = format!(
            "LANG=C.UTF-8\nJAVA_HOME=/usr/lib/jvm\n{}\n{}\n",
            ENV_LINES[0], ENV_LINES[1]
        );
        assert_eq!(env_intact(&good), Ok(()));
        for (bad, why) in [
            (format!("{good}LD_PRELOAD=/tmp/x.so\n"), "sets LD_PRELOAD"),
            (
                format!("{good}LD_LIBRARY_PATH=/tmp\n"),
                "sets LD_LIBRARY_PATH",
            ),
            (
                format!("{good}ACTIONS_RUNNER_HOOK_JOB_STARTED=/tmp/x.sh\n"),
                "sets ACTIONS_RUNNER_HOOK_JOB_STARTED",
            ),
            (
                format!("LANG=C.UTF-8\n{}\n", ENV_LINES[0]),
                "lacks ACTIONS_RUNNER_HOOK_JOB_COMPLETED",
            ),
        ] {
            let e = env_intact(&bad).err().unwrap_or_default();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }
}
