//! The host installs runyard's new builds by itself (setting `follow`: release, dev or off), in
//! its OS maintenance window, before the OS updates: so that a host keeps up between two runs of
//! `runyard sync`, which installs the build the declaration names at once.
//!
//! Both install with `runyard host install`: the archive is downloaded (or taken from where your
//! machine delivered it, copied out first) and checked by root in a directory of its own
//! (SHA-256, build provenance, the version the program says; crate::builds), the program is
//! staged in /opt/runyard/build, which only root can write to, and that program runs the update (`runyard host update --detach`: the
//! transient unit runyard-update, which drains the runners, switches the release and starts them
//! again, or goes back to the previous release when the new one does not start). It is never an
//! older version than the host runs: a host on a development build of 0.21.0 that follows
//! release waits for 0.21.0. To go back, pin a version in the declaration and run `runyard sync`.
//!
//! Nothing is installed when the provenance cannot be checked (no read token for gh, no gh, no
//! network): the host keeps what it runs, and `status` and `doctor` say why.

use crate::builds::{self, Build};
use crate::host::Paths;
use crate::sys;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Release,
    Dev,
    Off,
}

impl Channel {
    pub fn of(conf: &sys::Conf) -> Channel {
        // RUNYARD_FOLLOW: its name before 0.21, until the update renames it (migrate_conf)
        let v = conf
            .values
            .get("RUNYARD_CHANNEL")
            .or_else(|| conf.values.get("RUNYARD_FOLLOW"));
        match v.map(String::as_str) {
            Some("dev") => Channel::Dev,
            Some("off") => Channel::Off,
            _ => Channel::Release,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Channel::Release => "release",
            Channel::Dev => "dev",
            Channel::Off => "off",
        }
    }
}

/// What this host runs.
#[derive(Debug, Clone)]
pub struct Current {
    pub version: semver::Version,
    /// The commit it was built from (40 hex digits).
    pub commit: String,
}

impl Current {
    pub fn this_program() -> Option<Current> {
        Some(Current {
            version: semver::Version::parse(env!("CARGO_PKG_VERSION")).ok()?,
            commit: crate::cli::update::BUILT_FROM.to_string(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to install, and why (for the record).
    Stay(String),
    /// Install this build.
    Take(Build),
}

/// What to install, from what the host runs and what is published. `published` is the latest
/// release's tag (Release) or the newest development build's commit (Dev).
pub fn decide(ch: Channel, cur: &Current, published: Result<&str, &str>) -> Decision {
    let published = match (ch, published) {
        (Channel::Off, _) => return Decision::Stay("channel is off".into()),
        (_, Err(e)) => return Decision::Stay(format!("cannot tell what is published: {e}")),
        (_, Ok(p)) => p,
    };
    match ch {
        Channel::Release => {
            let Some(v) = published
                .strip_prefix('v')
                .and_then(|v| semver::Version::parse(v).ok())
            else {
                return Decision::Stay(format!("'{published}' is not a release tag"));
            };
            if v > cur.version {
                Decision::Take(Build::Release(published.to_string()))
            } else if v == cur.version {
                Decision::Stay(format!("up to date ({published}, the latest release)"))
            } else {
                Decision::Stay(format!(
                    "this host runs {}, newer than the latest release {published}; it takes the first release after it",
                    cur.version
                ))
            }
        }
        Channel::Dev => {
            if !builds::valid_commit(published) {
                Decision::Stay(format!("'{published}' is not a commit"))
            } else if published == cur.commit {
                Decision::Stay(format!(
                    "up to date ({}, the newest development build)",
                    builds::short(published)
                ))
            } else {
                Decision::Take(Build::Dev(published.to_string()))
            }
        }
        Channel::Off => Decision::Stay("channel is off".into()),
    }
}

use super::upgrade::version_of;

/// A build may be installed only if it is not older than what runs (by version; a development
/// build of the same version is newer than nothing it replaces, so equal versions pass).
pub fn not_older(says: &str, cur: &Current) -> Result<(), String> {
    match version_of(says) {
        Some(v) if v >= cur.version => Ok(()),
        Some(v) => Err(format!(
            "the build says {v}, older than {} that this host runs; a channel never goes back (version = \"X.Y.Z\" in your declaration, then runyard sync, does)",
            cur.version
        )),
        None => Err(format!("cannot read the version of '{}'", says.trim())),
    }
}

fn dir(p: &Paths) -> PathBuf {
    p.var_lib.join("follow")
}

/// The record of the last look: "time result detail".
pub fn record(p: &Paths, result: &str, detail: &str) {
    let d = dir(p);
    let _ = crate::host::mkdir_mode(&d, 0o755);
    let line = format!(
        "{} {result} {detail}\n",
        crate::host::now_utc("%Y-%m-%dT%H:%M:%SZ")
    );
    let _ = crate::host::write_atomic(&d.join("last"), line.as_bytes(), 0o644);
    super::steps::append(&d.join("history"), line.trim_end());
}

/// (time, result, detail) of the last look.
pub fn last(p: &Paths) -> Option<(String, String, String)> {
    let t = fs::read_to_string(dir(p).join("last")).ok()?;
    let mut w = t.trim().splitn(3, ' ');
    Some((
        w.next()?.to_string(),
        w.next()?.to_string(),
        w.next().unwrap_or("").to_string(),
    ))
}

/// Whether this host is current enough to take jobs: its channel decided what to run within
/// `max_secs` (a look that found it up to date, or the switch to the release it runs), and the
/// newest look did not find that it cannot take the newest release by itself. `history` is the
/// channel's history ("time result detail" lines), `release` the id of the release in use
/// (it starts with the time of its switch).
pub fn fresh(history: &str, release: Option<&str>, now: i64, max_secs: i64) -> Result<(), String> {
    use crate::host::master::demand::epoch_of;
    let switched = release.and_then(|id| {
        let t = id.split('-').next()?;
        // 20261214T131743Z
        let (d, h) = t.split_once('T')?;
        if d.len() != 8 || h.len() != 7 {
            return None;
        }
        epoch_of(&format!(
            "{}-{}-{}T{}:{}:{}Z",
            d.get(0..4)?,
            d.get(4..6)?,
            d.get(6..8)?,
            h.get(0..2)?,
            h.get(2..4)?,
            h.get(4..6)?
        ))
    });
    let looks: Vec<(i64, &str, &str)> = history
        .lines()
        .filter_map(|l| {
            let mut w = l.splitn(3, ' ');
            Some((epoch_of(w.next()?)?, w.next()?, w.next().unwrap_or("")))
        })
        .collect();
    let ok = looks
        .iter()
        .filter(|(_, r, _)| *r == "ok")
        .map(|(t, _, _)| *t)
        .chain(switched)
        .max();
    if let Some((t, _, d)) = looks
        .iter()
        .filter(|(_, r, _)| *r == "blocked")
        .max_by_key(|(t, _, _)| *t)
        && ok.is_none_or(|o| *t > o)
    {
        return Err(format!(
            "this host cannot take the newest runyard by itself ({d}); it takes no job until runyard sync on your machine brings it up to date"
        ));
    }
    match ok {
        Some(t) if now - t <= max_secs => Ok(()),
        Some(t) => Err(format!(
            "this host last made sure it runs a current runyard {} h ago (more than {} h); it takes no job until its channel looks again in its OS maintenance window, or runyard sync on your machine brings it up to date",
            (now - t) / 3600,
            max_secs / 3600
        )),
        None => Err(
            "this host has not made sure it runs a current runyard; it takes no job until its channel looks in its OS maintenance window, or runyard sync on your machine brings it up to date"
                .into(),
        ),
    }
}

/// The oldest version that may take jobs while `latest` (a release tag) is the latest release:
/// the minor before it (0.20.0 when 0.21.x is the latest), as far back as an update carries a
/// host over (upgrade.rs). Older ones get fixes only by an update.
pub fn floor_of(latest: &semver::Version) -> semver::Version {
    semver::Version::new(latest.major, latest.minor.saturating_sub(1), 0)
}

/// Err when `cur` is below the floor of `latest` (a tag such as v0.22.0; anything else passes).
pub fn above_floor(latest: &str, cur: &semver::Version) -> Result<(), String> {
    let Some(l) = latest
        .strip_prefix('v')
        .and_then(|v| semver::Version::parse(v).ok())
    else {
        return Ok(());
    };
    let floor = floor_of(&l);
    if *cur < floor {
        return Err(format!(
            "this host runs runyard {cur}, older than {floor} (the minor before the latest release {latest}); it takes no job until runyard sync on your machine brings it up to date"
        ));
    }
    Ok(())
}

/// Keep the latest release's tag where fresh_in() reads it: the channel's answer when it follows
/// releases, else one more question to GitHub (a dev build's channel answers with a commit).
fn note_latest_release(p: &Paths, ch: Channel, offer: Option<&str>) {
    let tag = match (ch, offer) {
        (Channel::Release, Some(t)) => Some(t.to_string()),
        (Channel::Dev, _) if !crate::host::testing() => builds::latest_tag().ok(),
        _ => None,
    };
    if let Some(t) = tag.filter(|t| t.starts_with('v')) {
        let d = dir(p);
        let _ = crate::host::mkdir_mode(&d, 0o755);
        let _ = crate::host::write_atomic(
            &d.join("latest-release"),
            format!("{t}\n").as_bytes(),
            0o644,
        );
    }
}

/// fresh() for this host, by its settings (channel off: not checked).
pub fn fresh_here(p: &Paths, conf: &sys::Conf) -> Result<(), String> {
    fresh_in(&dir(p).join("history"), &p.opt.join("current"), conf)
}

/// fresh_here() with the channel's history and the link to the release in use given (doctor
/// reads them under the root it looks at).
pub fn fresh_in(history: &Path, current: &Path, conf: &sys::Conf) -> Result<(), String> {
    if Channel::of(conf) == Channel::Off {
        return Ok(());
    }
    if let (Ok(latest), Some(cur)) = (
        fs::read_to_string(history.with_file_name("latest-release")),
        Current::this_program(),
    ) {
        above_floor(latest.trim(), &cur.version)?;
    }
    let hours: i64 = conf
        .values
        .get("RUNYARD_STALE_AFTER_HOURS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(48);
    let days = conf
        .values
        .get("RUNYARD_OS_UPDATE_DAYS")
        .map(String::as_str)
        .unwrap_or("daily");
    fresh(
        &fs::read_to_string(history).unwrap_or_default(),
        fs::read_link(current)
            .ok()
            .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()))
            .as_deref(),
        super::osupdate::epoch_now(),
        (hours * 3600).max(window_gap_days(days) * 86400 + 86400),
    )
}

/// The most days from one window to the next (the channel looks once in each): 1 when daily,
/// 7 when weekly; an invalid list counts as daily (the setting is refused elsewhere).
fn window_gap_days(days: &str) -> i64 {
    let all = super::osupdate::DAYS;
    let Some(on) = super::osupdate::parse_days(days) else {
        return 1;
    };
    let mut idx: Vec<i64> = all
        .iter()
        .enumerate()
        .filter(|(_, d)| on.contains(d))
        .map(|(i, _)| i as i64)
        .collect();
    idx.sort_unstable();
    idx.dedup();
    let n = all.len() as i64;
    idx.iter()
        .zip(idx.iter().cycle().skip(1))
        .map(|(a, b)| (b - a).rem_euclid(n))
        .map(|g| if g == 0 { n } else { g })
        .max()
        .unwrap_or(1)
}

/// Has this window had its look? (A look that could not reach GitHub is tried again at the next
/// check; one that decided is not.)
pub fn done_in(p: &Paths, window: &str) -> bool {
    fs::read_to_string(dir(p).join("done")).is_ok_and(|d| d.trim() == window)
}

fn mark_done(p: &Paths, window: &str) {
    let d = dir(p);
    let _ = crate::host::mkdir_mode(&d, 0o755);
    let _ = fs::write(d.join("done"), format!("{window}\n"));
}

/// The read token gh checks the provenance with: that of runyard's owner if the host has one,
/// else any.
fn gh_token() -> Result<String, String> {
    let d = crate::host::master::demand::tokens_dir();
    // not root (status without sudo): what is there cannot be told
    if let Err(e) = fs::read_dir(&d)
        && e.kind() == std::io::ErrorKind::PermissionDenied
    {
        return Err(format!(
            "cannot read {} as this user (run with sudo) to tell whether a read token is there",
            d.display()
        ));
    }
    let mine = builds::repo()
        .split('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let mut owners = crate::host::master::demand::token_owners(&d);
    owners.sort_by_key(|o| *o != mine);
    let mut why = vec![];
    for o in &owners {
        match crate::host::master::demand::read_token(&d, o) {
            Ok(t) => return Ok(t),
            Err(e) => why.push(e.to_string()),
        }
    }
    Err(format!(
        "no read token in {} to check the build provenance with (runyard token set OWNER --host <host>){}",
        d.display(),
        if why.is_empty() {
            String::new()
        } else {
            format!(": {}", why.join("; "))
        }
    ))
}

/// What the channel offers now.
fn published(ch: Channel) -> Result<String, String> {
    // tests never ask GitHub: they lay out what is published (RUNYARD_DOWNLOAD_BASE)
    if crate::host::testing() && crate::host::test_env("RUNYARD_DOWNLOAD_BASE").is_none() {
        return Err("a test without RUNYARD_DOWNLOAD_BASE".into());
    }
    match ch {
        Channel::Release => builds::latest_tag(),
        Channel::Dev => builds::dev_commit(builds::HOST_TARGET),
        Channel::Off => Err("channel is off".into()),
    }
}

/// Put the checked program where the update runs it from: /opt/runyard/build/runyard, in a
/// directory root owns and only root can write to (one left otherwise by an older version is
/// replaced). Its path.
fn stage_program(p: &Paths, program: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = p.opt.join("build");
    let ours = |m: &fs::Metadata| {
        m.is_dir() && (crate::host::testing() || m.uid() == 0) && m.mode() & 0o022 == 0
    };
    match fs::symlink_metadata(&dir) {
        Ok(m) if ours(&m) => {}
        Ok(_) => {
            let away = p.opt.join(format!(".build.old.{}", std::process::id()));
            fs::rename(&dir, &away)
                .map_err(|e| format!("cannot move {} away: {e}", dir.display()))?;
            let _ = fs::remove_dir_all(&away).or_else(|_| fs::remove_file(&away));
        }
        Err(_) => {}
    }
    if fs::symlink_metadata(&dir).is_err() {
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let dest = dir.join("runyard");
    builds::install_over(program, &dest)?;
    Ok(dest)
}

pub enum Outcome {
    /// Nothing to do, or nothing could be done: go on with the OS updates.
    Stay,
    /// An update of runyard was started: the OS updates wait for the next check.
    Started,
}

/// The look of the OS maintenance window `window` (once per window, unless GitHub could not be
/// asked). `say` reports each line (the journal and the window's log).
pub fn run(
    p: &Paths,
    conf: &sys::Conf,
    window: &str,
    until: Option<i64>,
    say: &mut dyn FnMut(&str),
) -> Outcome {
    let ch = Channel::of(conf);
    if ch == Channel::Off || done_in(p, window) {
        return Outcome::Stay;
    }
    // how long the update may wait for running jobs: the rest of the window, less the time the
    // switch takes (none given: the update's own default, an hour)
    let job_wait = match until.map(|u| job_wait(u, super::osupdate::epoch_now())) {
        Some(None) => {
            say(&format!(
                "channel {}: too little of the window left to wait for jobs; the next window looks again",
                ch.name()
            ));
            record(
                p,
                "skipped",
                "too little of the window left; the next window looks again",
            );
            mark_done(p, window);
            return Outcome::Stay;
        }
        Some(Some(s)) => Some(s),
        None => None,
    };
    let Some(cur) = Current::this_program() else {
        let why = format!(
            "this program's version {} does not read; nothing was installed",
            env!("CARGO_PKG_VERSION")
        );
        say(&format!("channel {}: {why}", ch.name()));
        record(p, "failed", &why);
        return Outcome::Stay;
    };
    let offer = published(ch);
    note_latest_release(p, ch, offer.as_deref().ok());
    let d = match decide(ch, &cur, offer.as_deref().map_err(String::as_str)) {
        Decision::Take(b) if super::supervise::bad(p).contains(&b.token()) => {
            Decision::Stay(format!(
                "{} was installed here before and taken back (see {}); this host waits for the next build",
                b.token(),
                dir(p).join("bad").display()
            ))
        }
        d => d,
    };
    let build = match d {
        Decision::Stay(why) => {
            say(&format!("channel {}: {why}", ch.name()));
            if offer.is_ok() {
                record(p, "ok", &why);
                mark_done(p, window);
            } else {
                record(p, "failed", &why);
            }
            return Outcome::Stay;
        }
        Decision::Take(b) => b,
    };
    say(&format!(
        "channel {}: {} is newer than {} ({}); installing it",
        ch.name(),
        build.token(),
        cur.version,
        builds::short(&cur.commit)
    ));
    match install(p, &build, &cur, job_wait, &Source::Fetch, false, say) {
        Ok(()) => {
            record(p, "started", &format!("installing {}", build.token()));
            mark_done(p, window);
            Outcome::Started
        }
        Err(Stop::Failed(e)) => {
            say(&format!("channel {}: {e}; nothing was changed", ch.name()));
            record(
                p,
                "failed",
                &format!("{}: {e}; nothing was changed", build.token()),
            );
            mark_done(p, window);
            Outcome::Stay
        }
        Err(Stop::Blocked(e)) => {
            let d = blocked_detail(&build, &cur, &e);
            say(&format!("channel {}: {d}", ch.name()));
            record(p, "blocked", &d);
            mark_done(p, window);
            Outcome::Stay
        }
    }
}

/// Why an install stopped before anything changed.
enum Stop {
    /// It could not be done (network, checks, the update would not start).
    Failed(String),
    /// The new version needs a person to change something first (its check-upgrade).
    Blocked(String),
}

impl From<String> for Stop {
    fn from(e: String) -> Stop {
        Stop::Failed(e)
    }
}

/// The record of an install the new version refused: what to change, and when it is tried again.
pub fn blocked_detail(build: &Build, cur: &Current, why: &str) -> String {
    format!(
        "{} needs a change before it replaces {}: {why}; this host keeps {} until then, and the next window tries again (or runyard sync, after the change)",
        build.token(),
        cur.version,
        cur.version
    )
}

/// What the new program says of taking this host over from `cur` (host/upgrade.rs). A program
/// that cannot say counts as needing a person: nothing is installed on a guess.
fn check_upgrade(program: &str, cur: &Current) -> Result<(), Stop> {
    let from = cur.version.to_string();
    let o = sys::capture(
        program,
        &["host", "check-upgrade", "--from", &from, "--json"],
    );
    match serde_json::from_str::<super::upgrade::Report>(o.stdout.trim()) {
        Ok(r) if r.clear() && o.ok => Ok(()),
        Ok(r) if !r.clear() => Err(Stop::Blocked(r.blockers())),
        _ => Err(Stop::Blocked(format!(
            "it could not tell what it changes on this host (host check-upgrade: {})",
            o.stderr.lines().last().unwrap_or("no answer").trim()
        ))),
    }
}

/// Where a build comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// GitHub, checked here with the host's read token (SHA-256 and build provenance).
    Fetch,
    /// A directory your machine put it in after checking it there (the archive, SHA256SUMS and
    /// a file `tag` naming the build); checked here again, the provenance too where this host
    /// has a read token.
    Delivered(PathBuf),
}

fn install(
    p: &Paths,
    build: &Build,
    cur: &Current,
    job_wait: Option<u64>,
    source: &Source,
    allow_older: bool,
    say: &mut dyn FnMut(&str),
) -> Result<(), Stop> {
    // the build, downloaded or delivered, checked in a directory of root's own; nothing of
    // another user's is run (a delivered build is copied out of the admin user's home first)
    let token = match source {
        Source::Fetch => Some(gh_token()?),
        Source::Delivered(_) => gh_token().ok(),
    };
    let lines = std::cell::RefCell::new(Vec::<String>::new());
    let fetched = match source {
        Source::Fetch => {
            builds::fetch_build_with(build, builds::HOST_TARGET, token.as_deref(), &|s| {
                lines.borrow_mut().push(s.to_string())
            })
        }
        Source::Delivered(d) => {
            let said = fs::read_to_string(d.join("tag")).unwrap_or_default();
            if said.trim() != build.token() {
                return Err(Stop::Failed(format!(
                    "{} holds '{}', not {}",
                    d.display(),
                    said.trim(),
                    build.token()
                )));
            }
            let r = builds::take_delivered(d, build, builds::HOST_TARGET, token.as_deref(), &|s| {
                lines.borrow_mut().push(s.to_string())
            });
            // what was delivered is used up either way
            let _ = fs::remove_dir_all(d);
            r
        }
    };
    for l in lines.take() {
        say(&format!("  {l}"));
    }
    let mut f = fetched?;
    let staged = (|| {
        builds::check_runs(&mut f)?;
        if !allow_older {
            not_older(&f.version, cur)?;
        }
        stage_program(p, &f.program)
    })();
    let _ = fs::remove_dir_all(&f.dir);
    let program = staged?;
    let program = program.to_string_lossy().to_string();
    // the new version decides whether it can take this host over; if not, nothing else was
    // changed
    check_upgrade(&program, cur)?;
    let wait = job_wait.map(|s| s.to_string());
    // the version in use watches the new one (runyard-update, host/supervise.rs)
    let me = super::supervise::install_self(p)?;
    let token = build.token();
    let mut args = vec![
        "host",
        "update",
        "--detach",
        "--supervise",
        program.as_str(),
        "--token",
        token.as_str(),
    ];
    if let Some(w) = wait.as_deref() {
        args.extend(["--drain-timeout", w]);
    }
    let o = sys::capture(&me.to_string_lossy(), &args);
    for l in o.stdout.lines().chain(o.stderr.lines()) {
        say(&format!("  {l}"));
    }
    if o.ok {
        // `host update --detach` already said where the update runs and where its output goes
        Ok(())
    } else {
        Err(Stop::Failed("could not start the update".into()))
    }
}

/// The time the switch to a new build and the start of the runners take after the drain, kept
/// free at the end of a window.
pub const SWITCH_SECS: i64 = 15 * 60;
/// Less than this to wait for jobs is not worth starting an update for.
pub const MIN_WAIT_SECS: i64 = 10 * 60;

/// How long an update started at `now` in a window ending at `until` may wait for running jobs:
/// the rest of the window less [`SWITCH_SECS`]; None when that is under [`MIN_WAIT_SECS`].
pub fn job_wait(until: i64, now: i64) -> Option<u64> {
    let left = until - now - SWITCH_SECS;
    (left >= MIN_WAIT_SECS).then_some(left as u64)
}

/// Does the build of `detail` ("installing <token>") run now? None: the detail names none.
pub fn installed(detail: &str, cur: &Current) -> Option<bool> {
    let token = detail
        .strip_prefix("installing ")?
        .split_whitespace()
        .next()?;
    Some(match token.split_once('@') {
        Some((_, c)) => cur.commit.starts_with(c) || c.starts_with(&cur.commit),
        None => {
            semver::Version::parse(token.trim_start_matches('v')).is_ok_and(|v| v == cur.version)
        }
    })
}

/// One line for status and doctor, and whether it needs a look.
pub fn summary(p: &Paths, conf: &sys::Conf) -> (String, bool) {
    let ch = Channel::of(conf);
    if ch == Channel::Off {
        return (
            "off: this host installs the build your declaration pins, with runyard sync".into(),
            false,
        );
    }
    let what = match ch {
        Channel::Dev => "the newest development build",
        _ => "the latest release",
    };
    if let Err(e) = gh_token() {
        return (
            format!(
                "{what}, but it cannot check a build's provenance: {e}; it keeps the build it runs"
            ),
            true,
        );
    }
    match last(p) {
        None => (
            format!("{what}, installed by this host in its OS maintenance window (not looked yet)"),
            false,
        ),
        // an update it started that is not running and did not take: a job ran past the wait,
        // or the update failed; the next window tries again
        Some((t, r, d))
            if r == "started"
                && !super::osupdate::busy(p)
                && Current::this_program().is_some_and(|c| installed(&d, &c) == Some(false)) =>
        {
            (
                format!(
                    "{what}, installed by this host in its OS maintenance window; last look {t}: {d}, but it did not take (a job ran past the wait, or the update failed; log: {}); the next window tries again",
                    p.update_out.display()
                ),
                true,
            )
        }
        Some((t, r, d)) => (
            format!(
                "{what}, installed by this host in its OS maintenance window; last look {t}: {d}"
            ),
            r == "failed" || r == "blocked" || r == "rolled-back",
        ),
    }
}

/// What `runyard host install` is asked to do.
pub struct InstallOpts {
    /// The build (vX.Y.Z or dev@<commit>); none: the newest of the host's channel.
    pub build: Option<String>,
    /// Take the build from this directory (delivered by your machine) instead of GitHub.
    pub from: Option<PathBuf>,
    /// Install it even when it is older than what runs.
    pub allow_older: bool,
    /// How long the update waits for running jobs (seconds; none: its default).
    pub job_wait: Option<u64>,
    /// Run as the unit runyard-install and show its output: a lost connection ends only the view.
    pub detach: bool,
    /// With detach: say it as events (each line of the install and the update as output, then
    /// how it ended), for the machine that runs sync to lay out.
    pub events: bool,
}

const INSTALL_UNIT: &str = "runyard-install.service";

/// `runyard host install`: the one way a host installs a build of runyard (its own window,
/// `runyard sync`). Checked, checked out, asked whether it can take the host over
/// (check-upgrade), then switched by runyard-update with the version in use watching it.
pub fn install_main(o: InstallOpts) -> i32 {
    let p = Paths::get();
    if !crate::host::testing() && !sys::is_root() {
        crate::out::error("runyard: host install must run as root (sudo)");
        return 1;
    }
    if o.detach {
        return detach(&p, &o);
    }
    let conf = match fs::read_to_string(&p.conf) {
        Ok(t) => sys::Conf::parse(&t),
        Err(e) => {
            crate::out::error(&format!("runyard: cannot read {}: {e}", p.conf.display()));
            return 1;
        }
    };
    if super::osupdate::busy(&p) {
        crate::host::say("an update or OS maintenance runs now; nothing was changed");
        return 1;
    }
    let Some(cur) = Current::this_program() else {
        crate::out::error(&format!(
            "runyard: this program's version {} does not read; nothing was changed",
            env!("CARGO_PKG_VERSION")
        ));
        return 1;
    };
    let mut say = |l: &str| crate::host::say(l);
    let build = match o.build.as_deref() {
        Some(t) => match Build::parse(t) {
            Some(b) => b,
            None => {
                crate::out::error(&format!(
                    "runyard: '{t}' names no build (vX.Y.Z or dev@<commit>)"
                ));
                return 1;
            }
        },
        None => {
            let ch = Channel::of(&conf);
            let offer = published(ch);
            note_latest_release(&p, ch, offer.as_deref().ok());
            match decide(ch, &cur, offer.as_deref().map_err(String::as_str)) {
                Decision::Stay(why) => {
                    say(&why);
                    record(&p, if offer.is_ok() { "ok" } else { "failed" }, &why);
                    return i32::from(offer.is_err());
                }
                Decision::Take(b) => b,
            }
        }
    };
    if o.build.is_none() && super::supervise::bad(&p).contains(&build.token()) {
        let why = format!(
            "{} was installed here before and taken back; this host waits for the next build",
            build.token()
        );
        say(&why);
        record(&p, "ok", &why);
        return 0;
    }
    let source = match o.from {
        Some(d) => Source::Delivered(d),
        None => Source::Fetch,
    };
    // a delivered build was named by the machine that sent it
    if source == Source::Fetch {
        say(&format!(
            "installing {} over runyard {}",
            build.label(),
            env!("RUNYARD_VERSION_LONG")
        ));
    }
    match install(
        &p,
        &build,
        &cur,
        o.job_wait,
        &source,
        o.allow_older,
        &mut say,
    ) {
        Ok(()) => {
            record(&p, "started", &format!("installing {}", build.token()));
            0
        }
        Err(Stop::Failed(e)) => {
            say(&format!("{e}; nothing was changed"));
            record(
                &p,
                "failed",
                &format!("{}: {e}; nothing was changed", build.token()),
            );
            1
        }
        Err(Stop::Blocked(e)) => {
            let d = blocked_detail(&build, &cur, &e);
            say(&d);
            record(&p, "blocked", &d);
            1
        }
    }
}

/// Start `host install` (without --detach) as the unit runyard-install, show its output, then
/// the update's, so that the view can end at any time and nothing stops with it.
/// The command the detached unit runs, the program first: `host run-logged OUT CMD...` runs CMD
/// as it is (without the program, it ran the system's `host`, a DNS lookup tool).
fn install_args(exe: &str, o: &InstallOpts) -> Vec<String> {
    let mut args: Vec<String> = vec![exe.to_string(), "host".into(), "install".into()];
    if let Some(b) = &o.build {
        args.push(b.clone());
    }
    if let Some(d) = &o.from {
        args.extend(["--from".into(), d.to_string_lossy().to_string()]);
    }
    if o.allow_older {
        args.push("--allow-older".into());
    }
    if let Some(w) = o.job_wait {
        args.extend(["--job-wait".into(), w.to_string()]);
    }
    args
}

fn detach(p: &Paths, o: &InstallOpts) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(e) => e.to_string_lossy().to_string(),
        Err(e) => {
            crate::out::error(&format!("runyard: cannot find this program: {e}"));
            return 1;
        }
    };
    let out = p.log_dir.join("install.out");
    let args = install_args(&exe, o);
    let out_s = out.to_string_lossy().to_string();
    if args
        .iter()
        .chain(std::iter::once(&out_s))
        .any(|a| a.contains('$'))
    {
        crate::out::error("runyard: refusing an argument that contains a dollar sign");
        return 1;
    }
    let _ = crate::host::mkdir_mode(&p.log_dir, 0o755);
    let _ = fs::write(&out, "");
    let started = std::process::Command::new("systemd-run")
        .args([
            "--quiet",
            "--collect",
            "--unit=runyard-install",
            "--slice=runyard-system.slice",
            "--description=runyard host install",
            "--setenv=HOME=/root",
        ])
        .arg(&exe)
        .args(["host", "run-logged", &out_s])
        .args(&args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !started {
        crate::out::error(&format!(
            "runyard: could not start {INSTALL_UNIT} with systemd-run; nothing was changed"
        ));
        return 1;
    }
    let closed =
        "view closed; the install goes on on this host (its output: /var/log/runyard/install.out)";
    let closed_update =
        "view closed; the update goes on on this host (its output: /var/log/runyard/update.out)";
    if o.events {
        return detach_events(p, &out, closed, closed_update);
    }
    if let Err(c) = super::run_update::follow_unit(INSTALL_UNIT, &out, 0, closed) {
        return c;
    }
    match last(p) {
        Some((_, r, _)) if r == "started" => {
            // the install started this update, which emptied the file first: all of it is its
            // own (following from the old length showed only the end of a line, or nothing)
            match super::run_update::follow_unit(
                "runyard-update.service",
                &p.update_out,
                0,
                closed_update,
            ) {
                Ok(()) => match update_ended(last(p)) {
                    Ok(_) => 0,
                    Err(_) => 1,
                },
                Err(c) => c,
            }
        }
        Some((_, r, _)) if r == "ok" => 0,
        _ => 1,
    }
}

/// [`detach`] as events: every line of the install and of the update it starts is output (shown
/// there when it failed, or with --verbose), then one line says how it ended.
fn detach_events(p: &Paths, out: &Path, closed: &str, closed_update: &str) -> i32 {
    use crate::report::Event;
    let tell = crate::host::tell;
    crate::host::write_events();
    let mut lines = Lines::default();
    let mut follow = |unit: &str, file: &Path, closed: &str| -> Result<(), i32> {
        let r = super::run_update::follow_unit_with(unit, file, 0, &mut |b| lines.feed(b));
        lines.end();
        if r.is_err() {
            tell(Event::Warn {
                text: closed.into(),
            });
        }
        r
    };
    if let Err(c) = follow(INSTALL_UNIT, out, closed) {
        return c;
    }
    let (what, detail) = last(p).map(|(_, r, d)| (r, d)).unwrap_or_default();
    match what.as_str() {
        "started" => {}
        // the build that runs is the one asked for
        "ok" => {
            tell(Event::Ok { text: detail });
            return 0;
        }
        _ => {
            tell(Event::Fail {
                text: format!("not installed: {detail}"),
            });
            return 1;
        }
    }
    if let Err(c) = follow("runyard-update.service", &p.update_out, closed_update) {
        return c;
    }
    match update_ended(last(p)) {
        Ok(text) => {
            tell(Event::Ok { text });
            0
        }
        Err(text) => {
            tell(Event::Fail { text });
            1
        }
    }
}

/// How the update an install started ended, by what runyard-update recorded last: Ok only when
/// the new build was switched in and checked; anything else, said as it is.
fn update_ended(last: Option<(String, String, String)>) -> Result<String, String> {
    let (result, detail) = last.map(|(_, r, d)| (r, d)).unwrap_or_default();
    match result.as_str() {
        "ok" if detail.starts_with("installed ") => {
            Ok("installed; it works here after the switch".into())
        }
        "rolled-back" => Err(format!("installed, but taken back: {detail}")),
        "started" => Err(
            "the update was stopped before it ended; the host runs the build it ran before".into(),
        ),
        "" => Err("the update recorded no result; the host may run the build it ran before (runyard doctor)".into()),
        _ => Err(format!("not switched: {detail}")),
    }
}

/// Text as it comes, a line at a time: an event as it is, any other line as output.
#[derive(Default)]
struct Lines {
    rest: Vec<u8>,
}

impl Lines {
    fn feed(&mut self, bytes: &[u8]) {
        self.rest.extend_from_slice(bytes);
        while let Some(i) = self.rest.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.rest.drain(..=i).collect();
            Lines::one(&line);
        }
    }
    fn end(&mut self) {
        let rest = std::mem::take(&mut self.rest);
        if !rest.is_empty() {
            Lines::one(&rest);
        }
    }
    fn one(line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end();
        match serde_json::from_str::<crate::report::Event>(text) {
            Ok(e) => crate::host::tell(e),
            Err(_) => crate::host::say(text),
        }
    }
}

/// What `runyard sync --watch` shows before the sync: an install that runs on this host, then
/// the update it started. None when neither runs.
pub fn follow_running() -> Option<i32> {
    let p = Paths::get();
    let install = super::run_update::unit_running(INSTALL_UNIT);
    let update = "runyard-update.service";
    if !install && !super::run_update::unit_running(update) {
        return None;
    }
    let from = fs::metadata(&p.update_out).map(|m| m.len()).unwrap_or(0);
    if install {
        let closed = "view closed; the install goes on on this host (its output: /var/log/runyard/install.out)";
        if let Err(c) =
            super::run_update::follow_unit(INSTALL_UNIT, &p.log_dir.join("install.out"), 0, closed)
        {
            return Some(c);
        }
    }
    if super::run_update::unit_running(update) {
        crate::host::say("the update of runyard runs (its output from here on):");
        let closed = "view closed; the update goes on on this host (its output: /var/log/runyard/update.out)";
        if let Err(c) = super::run_update::follow_unit(update, &p.update_out, from, closed) {
            return Some(c);
        }
    }
    Some(match last(&p) {
        Some((_, r, _)) if r == "ok" || r == "started" => 0,
        _ => 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cur(v: &str) -> Current {
        Current {
            version: semver::Version::parse(v).unwrap_or_else(|_| semver::Version::new(0, 0, 0)),
            commit: "a".repeat(40),
        }
    }

    #[test]
    fn the_program_is_staged_in_a_directory_others_cannot_write_to() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("runyard-stage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut p = Paths::get();
        p.opt = root.join("opt");
        let build = p.opt.join("build");
        fs::create_dir_all(&build).unwrap_or_default();
        // left writable for others, with a file in it: replaced, not used
        fs::set_permissions(&build, fs::Permissions::from_mode(0o777)).unwrap_or_default();
        fs::write(build.join("planted"), "x").unwrap_or_default();
        let prog = root.join("prog");
        fs::write(&prog, "#!/bin/sh\n").unwrap_or_default();
        let dest = stage_program(&p, &prog).unwrap_or_default();
        assert_eq!(dest, build.join("runyard"));
        assert!(!build.join("planted").exists());
        let mode = fs::metadata(&build)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0);
        assert_eq!(mode, 0o755);
        assert_eq!(fs::read(&dest).unwrap_or_default(), b"#!/bin/sh\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_update_counts_as_made_only_when_its_build_was_switched_in() {
        let l = |r: &str, d: &str| Some((String::new(), r.to_string(), d.to_string()));
        assert!(update_ended(l("ok", "installed dev@abc; checked after the switch")).is_ok());
        for (r, d, says) in [
            (
                "ok",
                "dev@abc: nothing was switched",
                "not switched: dev@abc",
            ),
            (
                "failed",
                "dev@abc: the update ended with exit code 3",
                "not switched: dev@abc",
            ),
            ("started", "installing dev@abc", "stopped before it ended"),
            (
                "rolled-back",
                "dev@abc was installed and taken back",
                "taken back",
            ),
        ] {
            let e = update_ended(l(r, d)).unwrap_err();
            assert!(e.contains(says), "{r}: {e}");
        }
        assert!(update_ended(None).unwrap_err().contains("no result"));
    }

    #[test]
    fn the_update_waits_for_jobs_until_the_window_ends() {
        // a window of 3 hours, looked at its start: 2 h 45 min for jobs, 15 min for the switch
        assert_eq!(job_wait(3 * 3600, 0), Some(2 * 3600 + 45 * 60));
        // 25 minutes left: 10 to wait; less than that is not worth it
        assert_eq!(job_wait(25 * 60, 0), Some(600));
        assert_eq!(job_wait(24 * 60, 0), None);
        assert_eq!(job_wait(0, 100), None);
    }

    #[test]
    fn an_update_that_did_not_take_is_told_apart() {
        let c = Current {
            version: semver::Version::new(0, 21, 0),
            commit: "2c36742c98e131ef46143d88b2477978e11e6267".into(),
        };
        assert_eq!(installed("installing v0.21.0", &c), Some(true));
        assert_eq!(installed("installing v0.22.0", &c), Some(false));
        assert_eq!(installed("installing dev@2c36742c98e1", &c), Some(true));
        assert_eq!(installed("installing dev@ec2195ca4114", &c), Some(false));
        assert_eq!(installed("up to date", &c), None);
    }

    #[test]
    fn a_refused_install_says_what_to_change_and_what_the_host_keeps() {
        let d = blocked_detail(
            &Build::Release("v0.22.0".into()),
            &cur("0.21.0"),
            "line 3: follow = nightly: set follow in the declaration",
        );
        assert!(
            d.starts_with("v0.22.0 needs a change before it replaces 0.21.0: line 3"),
            "{d}"
        );
        assert!(
            d.contains("this host keeps 0.21.0") && d.contains("next window tries again"),
            "{d}"
        );
    }

    #[test]
    fn a_release_is_taken_only_when_newer() {
        assert_eq!(
            decide(Channel::Release, &cur("0.20.0"), Ok("v0.21.0")),
            Decision::Take(Build::Release("v0.21.0".into()))
        );
        assert!(matches!(
            decide(Channel::Release, &cur("0.20.0"), Ok("v0.20.0")),
            Decision::Stay(w) if w.contains("up to date")
        ));
        // a development build of 0.21.0 waits for 0.21.0, and takes it
        assert!(matches!(
            decide(Channel::Release, &cur("0.21.0-DEV"), Ok("v0.20.0")),
            Decision::Stay(w) if w.contains("newer than the latest release")
        ));
        assert_eq!(
            decide(Channel::Release, &cur("0.21.0-DEV"), Ok("v0.21.0")),
            Decision::Take(Build::Release("v0.21.0".into()))
        );
        assert!(matches!(
            decide(Channel::Release, &cur("0.20.0"), Ok("latest")),
            Decision::Stay(_)
        ));
    }

    #[test]
    fn a_development_build_is_taken_when_it_is_another_commit() {
        let c = "b".repeat(40);
        assert_eq!(
            decide(Channel::Dev, &cur("0.21.0-DEV"), Ok(&c)),
            Decision::Take(Build::Dev(c.clone()))
        );
        assert!(matches!(
            decide(Channel::Dev, &cur("0.21.0-DEV"), Ok(&"a".repeat(40))),
            Decision::Stay(w) if w.contains("up to date")
        ));
        assert!(matches!(
            decide(Channel::Dev, &cur("0.21.0-DEV"), Ok("nope")),
            Decision::Stay(_)
        ));
    }

    #[test]
    fn off_and_unknown_stay() {
        assert!(matches!(
            decide(Channel::Off, &cur("0.20.0"), Ok("v9.0.0")),
            Decision::Stay(w) if w == "channel is off"
        ));
        assert!(matches!(
            decide(Channel::Release, &cur("0.20.0"), Err("offline")),
            Decision::Stay(w) if w.contains("cannot tell what is published: offline")
        ));
    }

    #[test]
    fn never_back() {
        let c = cur("0.21.0-DEV");
        assert!(not_older("runyard 0.21.0-DEV (abc1234, dev build)", &c).is_ok());
        assert!(not_older("runyard 0.21.0 (abc1234)", &c).is_ok());
        assert!(not_older("runyard 0.22.0-DEV (abc1234, dev build)", &c).is_ok());
        let e = not_older("runyard 0.20.0 (abc1234)", &c).unwrap_err();
        assert!(e.contains("a channel never goes back"), "{e}");
        assert!(not_older("garbage", &c).is_err());
    }

    #[test]
    fn the_detached_install_runs_this_program() {
        let o = InstallOpts {
            build: Some("dev@0123".into()),
            from: Some(PathBuf::from("/tmp/incoming")),
            allow_older: true,
            job_wait: None,
            detach: true,
            events: true,
        };
        assert_eq!(
            install_args("/usr/local/bin/runyard", &o),
            [
                "/usr/local/bin/runyard",
                "host",
                "install",
                "dev@0123",
                "--from",
                "/tmp/incoming",
                "--allow-older"
            ]
        );
    }

    #[test]
    fn the_channel_comes_from_the_setting() {
        let c = |t: &str| sys::Conf::parse(t);
        assert_eq!(Channel::of(&c("")), Channel::Release);
        assert_eq!(Channel::of(&c("RUNYARD_CHANNEL=dev\n")), Channel::Dev);
        assert_eq!(Channel::of(&c("RUNYARD_FOLLOW=dev\n")), Channel::Dev);
        assert_eq!(Channel::of(&c("RUNYARD_FOLLOW=off\n")), Channel::Off);
    }

    #[test]
    fn current_enough_to_take_jobs() {
        let now = crate::host::master::demand::epoch_of("2026-12-14T12:00:00Z").unwrap_or(0);
        let day = 86400;
        let release = Some("20261213T120000Z-abc1234");
        // switched in a day ago: fresh
        assert_eq!(fresh("", release, now, 2 * day), Ok(()));
        // three days ago, no look since: stale
        assert!(fresh("", Some("20261211T120000Z-abc1234"), now, 2 * day).is_err());
        // an up-to-date look an hour ago keeps an old release fresh
        let h = "2026-12-14T11:00:00Z ok up to date (v0.22.0, the latest release)\n";
        assert_eq!(
            fresh(h, Some("20261201T000000Z-abc1234"), now, 2 * day),
            Ok(())
        );
        // a failed look does not count
        let h = "2026-12-14T11:00:00Z failed cannot tell what is published\n";
        assert!(fresh(h, Some("20261201T000000Z-abc1234"), now, 2 * day).is_err());
        // blocked after the last good look: no jobs, whatever the time
        let h = "2026-12-14T10:00:00Z ok up to date\n2026-12-14T11:00:00Z blocked v0.24.0 cannot take over 0.21\n";
        let e = fresh(h, release, now, 2 * day).err().unwrap_or_default();
        assert!(e.contains("runyard sync"), "{e}");
        // a switch after the block (sync brought it up to date) clears it
        assert_eq!(
            fresh(h, Some("20261214T113000Z-def5678"), now, 2 * day),
            Ok(())
        );
        // nothing known: not fresh
        assert!(fresh("", None, now, 2 * day).is_err());
    }

    #[test]
    fn days_between_windows() {
        assert_eq!(window_gap_days("daily"), 1);
        assert_eq!(window_gap_days("sat,sun"), 6);
        assert_eq!(window_gap_days("wed"), 7);
        assert_eq!(window_gap_days("mon,thu"), 4);
        assert_eq!(window_gap_days("nonsense"), 1);
    }

    #[test]
    fn the_floor_is_the_minor_before_the_latest_release() {
        let v = |s: &str| semver::Version::parse(s).unwrap_or(semver::Version::new(9, 9, 9));
        assert_eq!(floor_of(&v("0.22.0")), v("0.21.0"));
        assert!(above_floor("v0.22.0", &v("0.21.3")).is_ok());
        assert!(above_floor("v0.22.0", &v("0.23.0-DEV.4")).is_ok());
        let e = above_floor("v0.22.0", &v("0.20.9"))
            .err()
            .unwrap_or_default();
        assert!(
            e.contains("older than 0.21.0") && e.contains("runyard sync"),
            "{e}"
        );
        // nothing to go by: no floor
        assert!(above_floor("", &v("0.1.0")).is_ok());
        assert_eq!(floor_of(&v("1.0.2")), v("1.0.0"));
    }
}
