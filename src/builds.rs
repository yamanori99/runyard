//! Builds of runyard on GitHub: a release (tag vX.Y.Z), or a development build of the default
//! branch (a pre-release `dev-<commit, 12 digits>`, published by .github/workflows/dev.yml after
//! each successful CI of `main`, which keeps only the newest; GitHub's "latest release"
//! never names a pre-release). Find one, download a platform's archive
//! with SHA256SUMS, and check it before anything uses it. An archive is accepted only if (1) its
//! SHA-256 matches SHA256SUMS of the same release, (2) its build provenance verifies with
//! `gh attestation verify` (signed in runyard's repository; a development build by dev.yml, from
//! the default branch at the commit its name gives), and (3) the program in it reports that
//! release's version and is a release build, or, for the development build, a development build
//! of that commit. Nothing is installed here.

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

/// Whether this program was built here (`cargo install`, `cargo build`) and not by the release or
/// the development build workflow: nothing checked it, and it may hold changes of a checkout.
pub fn is_local_build() -> bool {
    env!("RUNYARD_CHANNEL") == "local"
}

/// Where this program comes from, in words: a release, a development build, or built locally.
pub fn origin() -> &'static str {
    match env!("RUNYARD_CHANNEL") {
        "release" => "release",
        "dev" => "development build (checked, from GitHub)",
        _ => "built locally (not a published build)",
    }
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

/// What a host is told a development build is: dev@<commit>; and the start of the archive's name.
pub const DEV_TAG: &str = "dev";

/// The tag of the pre-release of the development build of `commit`: dev-<12 digits>. One tag per
/// build: a published release is immutable on GitHub (its assets and tag cannot change), so a
/// development build is never replaced in place.
pub fn dev_release_tag(commit: &str) -> String {
    format!("{DEV_TAG}-{}", commit.get(..12).unwrap_or(commit))
}

/// What a host or this machine gets: a release, or the development build of one commit of the
/// default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Build {
    Release(String),
    Dev(String),
}

impl Build {
    /// The build a token names (vX.Y.Z, or dev@<commit>), if it is one.
    pub fn parse(token: &str) -> Option<Build> {
        if let Some(c) = token.strip_prefix(&format!("{DEV_TAG}@")) {
            return valid_commit(c).then(|| Build::Dev(c.to_string()));
        }
        valid_tag(token).then(|| Build::Release(token.to_string()))
    }
    /// How install-cli.sh is told which build was delivered: vX.Y.Z, or dev@<commit>.
    pub fn token(&self) -> String {
        match self {
            Build::Release(t) => t.clone(),
            Build::Dev(c) => format!("{DEV_TAG}@{c}"),
        }
    }
    /// How a person reads it: the tag, or "dev build" and the commit's first 7 digits.
    pub fn label(&self) -> String {
        match self {
            Build::Release(t) => t.clone(),
            Build::Dev(c) => format!("dev build {}", c.get(..7).unwrap_or(c)),
        }
    }
    /// The archive (and its top directory, without .tar.gz) for `target`.
    pub fn name(&self, target: &str) -> String {
        match self {
            Build::Release(t) => format!("runyard-{t}-{target}"),
            Build::Dev(c) => format!("runyard-{DEV_TAG}-{c}-{target}"),
        }
    }
}

pub fn short(c: &str) -> &str {
    c.get(..7).unwrap_or(c)
}

/// Is `c` a full commit id (40 lowercase hexadecimal digits)?
pub fn valid_commit(c: &str) -> bool {
    c.len() == 40 && c.chars().all(|x| matches!(x, '0'..='9' | 'a'..='f'))
}

/// The commit of the development build for `target` that SHA256SUMS of the pre-release lists:
/// runyard-dev-<commit>-<target>.tar.gz.
pub fn dev_commit_in(sums: &str, target: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (_, name) = l.split_once(char::is_whitespace)?;
        let c = name
            .trim_start()
            .trim_start_matches('*')
            .strip_prefix(&format!("runyard-{DEV_TAG}-"))?
            .strip_suffix(&format!("-{target}.tar.gz"))?;
        valid_commit(c).then(|| c.to_string())
    })
}

/// The newest development build: the tag of the pre-release named dev-<12 hex digits> with the
/// highest version in its title (0.22.0-DEV.10), and that title. A test points at a file
/// `dev-latest` instead (no title).
fn latest_dev() -> Result<(String, Option<String>), String> {
    latest_dev_answer()?.ok_or_else(|| {
        format!(
            "no development build is published on https://github.com/{}/releases",
            repo()
        )
    })
}

/// [`latest_dev`], telling apart none published (Ok(None)) and no answer (Err).
fn latest_dev_answer() -> Result<Option<(String, Option<String>)>, String> {
    let (base, _) = base();
    if let Some(dir) = base.strip_prefix("file://") {
        let f = Path::new(dir).join("dev-latest");
        return match fs::read_to_string(&f) {
            Ok(t) => Ok(Some((t.trim().to_string(), None))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", f.display())),
        };
    }
    let path = format!("repos/{}/releases?per_page=30", repo());
    let body = match Captured::gh(&["api", &path]).output() {
        Ok(o) if o.status.success() => o.stdout,
        _ => curl(&[
            "-H",
            "Accept: application/vnd.github+json",
            &format!("https://api.github.com/{path}"),
        ])
        .map_err(|e| format!("cannot ask GitHub for the development builds: {e}"))?,
    };
    let list: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| format!("GitHub's list of releases does not read: {e}"))?;
    Ok(newest_dev(&list))
}

/// GitHub's answer to `path` (gh when signed in, else curl).
fn api_json(path: &str) -> Result<serde_json::Value, String> {
    let body = match Captured::gh(&["api", path]).output() {
        Ok(o) if o.status.success() => o.stdout,
        _ => curl(&[
            "-H",
            "Accept: application/vnd.github+json",
            &format!("https://api.github.com/{path}"),
        ])?,
    };
    serde_json::from_slice(&body).map_err(|e| format!("GitHub's answer does not read: {e}"))
}

/// Whether the newest commit of the default branch has its development build.
#[derive(Debug, PartialEq)]
pub enum MainDev {
    /// It has (or it cannot be told: then what is published is used).
    Published,
    /// Its checks or its build still run: its commit, the seconds since they began, the run
    /// that is waited for (none: none has begun yet), and in words where it is.
    Pending {
        commit: String,
        since: u64,
        run: Option<RunRef>,
        phase: String,
    },
    /// They ended without one: its commit, and how (`Lint failed`, `its build was cancelled`).
    NotMade { commit: String, why: String },
    /// GitHub did not answer: the commit if it said that much, and what went wrong.
    Unknown { commit: Option<String>, why: String },
}

/// A workflow run as GitHub lists it: enough to say where it is and to link to it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRef {
    pub id: u64,
    /// The workflow's name: `Lint`, `Development build`.
    pub workflow: String,
    pub url: Option<String>,
    /// `queued`, `in_progress`, `completed`, ...
    pub status: String,
    pub conclusion: Option<String>,
}

impl RunRef {
    fn of(run: &serde_json::Value) -> Option<RunRef> {
        let text = |k: &str| run.get(k).and_then(|v| v.as_str()).map(str::to_string);
        Some(RunRef {
            id: run.get("id")?.as_u64()?,
            workflow: text("name")?,
            url: text("html_url"),
            status: text("status").unwrap_or_default(),
            conclusion: text("conclusion"),
        })
    }
}

/// Where a run is, in words, from the run and GitHub's list of its jobs (none: not asked): which
/// job and which of its steps runs, as GitHub reports them. Nothing is guessed: a run that GitHub
/// says is queued is queued, and a run without its jobs is said by its status only.
pub fn phase_of(run: &RunRef, jobs: Option<&serde_json::Value>) -> String {
    let w = &run.workflow;
    if run.status == "completed" {
        return match run.conclusion.as_deref() {
            Some("cancelled") => format!("{w} was cancelled; waiting in case it is run again"),
            Some(c) => format!("{w} ended: {c}"),
            None => format!("{w} ended"),
        };
    }
    if run.status != "in_progress" {
        return format!(
            "{w} is {} (GitHub has not started it on a machine yet)",
            run.status.replace('_', " ")
        );
    }
    let jobs: Vec<&serde_json::Value> = jobs
        .and_then(|j| j.get("jobs"))
        .and_then(|j| j.as_array())
        .map(|j| j.iter().collect())
        .unwrap_or_default();
    if jobs.is_empty() {
        return format!("{w} runs");
    }
    fn status(j: &serde_json::Value) -> &str {
        j.get("status").and_then(|s| s.as_str()).unwrap_or("")
    }
    let name = |j: &serde_json::Value| {
        j.get("name")
            .and_then(|s| s.as_str())
            .unwrap_or("a job")
            .to_string()
    };
    let done = jobs.iter().filter(|j| status(j) == "completed").count();
    let of_jobs = if jobs.len() > 1 {
        format!(" ({done} of {} jobs done)", jobs.len())
    } else {
        String::new()
    };
    let running: Vec<&&serde_json::Value> =
        jobs.iter().filter(|j| status(j) == "in_progress").collect();
    let Some(first) = running.first() else {
        return format!("{w}: no job runs at this moment{of_jobs}");
    };
    let steps: Vec<&serde_json::Value> = first
        .get("steps")
        .and_then(|s| s.as_array())
        .map(|s| s.iter().collect())
        .unwrap_or_default();
    let step = steps
        .iter()
        .position(|s| status(s) == "in_progress")
        .and_then(|i| Some((i + 1, steps.get(i)?)));
    let mut text = format!("{w}, job {}", name(first));
    if let Some((n, s)) = step {
        text.push_str(&format!(
            ", step {n} of {} ({})",
            steps.len(),
            s.get("name").and_then(|x| x.as_str()).unwrap_or("unnamed")
        ));
    }
    if running.len() > 1 {
        text.push_str(&format!(
            " and {} running",
            crate::report::count(running.len() - 1, "more job", "more jobs")
        ));
    }
    text.push_str(&of_jobs);
    text
}

/// [`MainDev`] from the default branch's newest commit and the workflow runs of that commit
/// (Lint, then Development build), given the newest published development build's tag.
pub fn main_dev_of(head: &str, runs: &serde_json::Value, published: &str, now: i64) -> MainDev {
    if head.len() < 12 || dev_release_tag(head) == published {
        return MainDev::Published;
    }
    let runs: Vec<&serde_json::Value> = runs
        .get("workflow_runs")
        .and_then(|r| r.as_array())
        .map(|r| {
            r.iter()
                .filter(|x| {
                    matches!(
                        x.get("name").and_then(|n| n.as_str()),
                        Some("Lint" | "Development build")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    // A build run that an earlier commit's Lint started (it ended after this commit reached the
    // branch) is listed under this commit too: it runs here, sees that CI passed the other
    // commit, and ends in success without building (dev.yml). Such a run began before this
    // commit's own Lint passed; it says nothing of this commit's build.
    let passed_at = runs
        .iter()
        .filter(|r| {
            r.get("name").and_then(|n| n.as_str()) == Some("Lint")
                && r.get("conclusion").and_then(|c| c.as_str()) == Some("success")
        })
        .filter_map(|r| time_of(r, "updated_at"))
        .max();
    // A build run skipped as a whole is one that an earlier commit's Lint started after the
    // branch had moved on (dev.yml): not this commit's either.
    let runs: Vec<&serde_json::Value> = runs
        .into_iter()
        .filter(|r| {
            let build = r.get("name").and_then(|n| n.as_str()) == Some("Development build");
            let ended = r.get("conclusion").and_then(|c| c.as_str());
            let earlier = build
                && ended == Some("success")
                && matches!((time_of(r, "created_at"), passed_at), (Some(c), Some(p)) if c < p);
            !(earlier || (build && ended == Some("skipped")))
        })
        .collect();
    let commit = head.to_string();
    // a cancelled run (a job that found no machine in time) is likely run again: wait for it
    // the run waited for: one that has not ended (the build rather than the checks, which it
    // follows), else a cancelled one; since the first of them began
    let waited: Vec<&&serde_json::Value> = runs
        .iter()
        .filter(|r| {
            r.get("status").and_then(|s| s.as_str()) != Some("completed")
                || r.get("conclusion").and_then(|c| c.as_str()) == Some("cancelled")
        })
        .collect();
    let running = waited.iter().filter_map(|r| time_of(r, "created_at")).min();
    let current = waited
        .iter()
        .max_by_key(|r| {
            (
                r.get("status").and_then(|s| s.as_str()) != Some("completed"),
                r.get("name").and_then(|n| n.as_str()) == Some("Development build"),
            )
        })
        .and_then(|r| RunRef::of(r));
    match running {
        Some(t) => MainDev::Pending {
            commit,
            since: (now - t).max(0) as u64,
            phase: current
                .as_ref()
                .map(|r| phase_of(r, None))
                .unwrap_or_else(|| "its runs have not started".into()),
            run: current,
        },
        // the build starts when Lint has passed: a moment when neither runs
        None if runs.iter().any(|r| {
            r.get("name").and_then(|n| n.as_str()) == Some("Lint")
                && r.get("conclusion").and_then(|c| c.as_str()) == Some("success")
        }) && !runs
            .iter()
            .any(|r| r.get("name").and_then(|n| n.as_str()) == Some("Development build")) =>
        {
            MainDev::Pending {
                commit,
                since: 0,
                run: None,
                phase: "its checks passed; its build has not started yet".into(),
            }
        }
        None if runs.is_empty() => MainDev::Pending {
            commit,
            since: 0,
            run: None,
            phase: "no run has started for it yet".into(),
        },
        None => MainDev::NotMade {
            commit,
            why: why_not_made(&runs),
        },
    }
}

/// A time of a workflow run (`2026-12-14T05:45:24Z`), in seconds since 1970.
fn time_of(run: &serde_json::Value, field: &str) -> Option<i64> {
    let t = run.get(field)?.as_str()?;
    crate::host::master::demand::parse_expiry(&format!(
        "{} UTC",
        t.trim_end_matches('Z').replacen('T', " ", 1)
    ))
}

/// How the runs of a commit ended without a development build, in words.
fn why_not_made(runs: &[&serde_json::Value]) -> String {
    let ended = |name: &str| {
        runs.iter()
            .find(|r| r.get("name").and_then(|n| n.as_str()) == Some(name))
            .and_then(|r| r.get("conclusion").and_then(|c| c.as_str()))
    };
    match (ended("Lint"), ended("Development build")) {
        (_, Some(c)) if c != "success" => format!("its build ended: {c}"),
        (Some(c), _) if c != "success" => format!("its checks ended: {c}"),
        _ => "no build was made for it".into(),
    }
}

fn main_dev(published: &str) -> MainDev {
    main_dev_with(published, &mut |p| api_json(p), crate::host::unix_now())
}

/// [`main_dev`] with GitHub's answers from `get` (a path below api.github.com).
fn main_dev_with(
    published: &str,
    get: &mut dyn FnMut(&str) -> Result<serde_json::Value, String>,
    now: i64,
) -> MainDev {
    let r = repo();
    let head = match get(&format!("repos/{r}/commits/HEAD")) {
        Ok(h) => h,
        Err(why) => return MainDev::Unknown { commit: None, why },
    };
    let Some(sha) = head.get("sha").and_then(|s| s.as_str()) else {
        return MainDev::Unknown {
            commit: None,
            why: "GitHub's answer names no commit".into(),
        };
    };
    if dev_release_tag(sha) == published {
        return MainDev::Published;
    }
    match get(&format!(
        "repos/{r}/actions/runs?head_sha={sha}&per_page=20"
    )) {
        Ok(runs) => match main_dev_of(sha, &runs, published, now) {
            // where the run is: its jobs and their steps (without them, its status says it)
            MainDev::Pending {
                commit,
                since,
                run: Some(run),
                phase,
            } if run.status == "in_progress" => {
                let phase = match get(&format!("repos/{r}/actions/runs/{}/jobs", run.id)) {
                    Ok(jobs) => phase_of(&run, Some(&jobs)),
                    Err(_) => phase,
                };
                MainDev::Pending {
                    commit,
                    since,
                    run: Some(run),
                    phase,
                }
            }
            other => other,
        },
        Err(why) => MainDev::Unknown {
            commit: Some(sha.to_string()),
            why,
        },
    }
}

/// When the default branch has a commit whose development build is still being made, wait for it
/// (at most 15 minutes), saying so: this machine and the hosts are then on what is on the default
/// branch, not one build behind. While it waits, one line says where the run is as GitHub
/// reports it (the job and its step) and how long this has waited, with a link to the run: on a
/// terminal the line is rewritten in place, elsewhere a line is added each time the step
/// changes. A build that will not come (its checks or its build failed, or the commit makes
/// none) is said at once, and the newest published one is used and returned: which commit it
/// stands in for, and why. A wait that ends before the build (Ctrl-C, 15 minutes, no answer from
/// GitHub) is an error: nothing is to be changed, and the caller stops.
pub fn wait_for_main_dev(say: &mut dyn FnMut(&str)) -> Result<Option<String>, String> {
    const MOST: u64 = 15 * 60;
    if base().0.starts_with("file://") {
        return Ok(None);
    }
    let start = std::time::Instant::now();
    let mut said = false;
    let mut waiting_for: String;
    let mut unanswered = 0;
    let mut live = Live::new();
    // what was said last: the run linked, and (not on a terminal) the phase
    let mut linked: Option<u64> = None;
    let mut last_phase = String::new();
    let _guard = CtrlC::catch();
    loop {
        // a build published meanwhile is the newest now
        let published = match latest_dev() {
            Ok((p, _)) => p,
            Err(e) => {
                live.clear();
                return Err(format!(
                    "cannot tell whether the default branch has a newer development build ({e}); nothing was changed"
                ));
            }
        };
        let using = published
            .trim_start_matches("dev-")
            .get(..7)
            .unwrap_or("")
            .to_string();
        let phase: String;
        match main_dev(&published) {
            MainDev::Published => {
                live.clear();
                if said {
                    say(&format!(
                        "its development build is published (waited {})",
                        minutes(start.elapsed().as_secs())
                    ));
                }
                return Ok(None);
            }
            MainDev::NotMade { commit, why } => {
                live.clear();
                say(&format!(
                    "the default branch is at {}, which has no development build ({why}); using {using}",
                    short(&commit)
                ));
                return Ok(Some(format!("{} ({why})", short(&commit))));
            }
            // a passing failure (a rate limit, the network) is tried again a few times
            MainDev::Unknown { commit, why } => {
                unanswered += 1;
                if unanswered >= 3 {
                    live.clear();
                    let at = commit.as_deref().map(short).unwrap_or("the default branch");
                    return Err(format!(
                        "GitHub did not answer whether {at} has its development build ({why}); nothing was changed. Try again later"
                    ));
                }
                waiting_for = commit
                    .as_deref()
                    .map(|c| short(c).to_string())
                    .unwrap_or_else(|| "the default branch".into());
                phase = last_phase.clone();
            }
            MainDev::Pending {
                commit,
                since,
                run,
                phase: p,
            } => {
                unanswered = 0;
                waiting_for = short(&commit).to_string();
                if !said {
                    said = true;
                    say(&format!(
                        "the default branch is at {}, whose development build is being made (begun {} ago); waiting for it, at most 15 min (Ctrl-C stops, changing nothing)",
                        short(&commit),
                        minutes(since)
                    ));
                }
                // the run, linked once (the checks', then the build's)
                if let Some(r) = &run
                    && linked != Some(r.id)
                    && let Some(url) = &r.url
                {
                    linked = Some(r.id);
                    live.clear();
                    say(&format!("{}: {url}", r.workflow));
                }
                phase = p;
            }
        }
        if !live.tty && !phase.is_empty() && phase != last_phase {
            say(&format!(
                "{waiting_for}: {phase} (waited {})",
                minutes(start.elapsed().as_secs())
            ));
        }
        last_phase = phase;
        if start.elapsed().as_secs() >= MOST {
            live.clear();
            return Err(format!(
                "the development build of {waiting_for} is still being made after 15 min ({last_phase}); nothing was changed. Run this again once it is published"
            ));
        }
        // asked again every 15 s; on a terminal the time waited goes on meanwhile
        for i in 0..150 {
            if CtrlC::caught() {
                live.clear();
                return Err(format!(
                    "stopped while waiting for the development build of {waiting_for}; nothing was changed"
                ));
            }
            if i % 10 == 0 && !last_phase.is_empty() {
                live.show(&format!(
                    "{waiting_for}: {last_phase} (waited {} of at most 15m)",
                    minutes(start.elapsed().as_secs())
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// 40s, 1m 40s.
fn minutes(secs: u64) -> String {
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s}s"),
        (m, s) => format!("{m}m {s}s"),
    }
}

/// One line rewritten in place on a terminal (nothing elsewhere): what a wait is at now. It is
/// cut to the terminal's width, so that rewriting it never leaves a wrapped part behind.
struct Live {
    tty: bool,
    shown: bool,
    st: crate::ui::Style,
}

impl Live {
    fn new() -> Live {
        Live {
            tty: std::io::IsTerminal::is_terminal(&std::io::stdout()),
            shown: false,
            st: crate::ui::Style::detect(),
        }
    }

    fn show(&mut self, text: &str) {
        if !self.tty {
            return;
        }
        let room = crate::ui::columns().saturating_sub(12);
        let text: String = if text.chars().count() > room {
            let mut t: String = text.chars().take(room.saturating_sub(3)).collect();
            t.push_str("...");
            t
        } else {
            text.to_string()
        };
        crate::out::part(&format!("\r\x1b[K  {} {text}", self.st.yellow("waiting")));
        self.shown = true;
    }

    fn clear(&mut self) {
        if self.shown {
            crate::out::part("\r\x1b[K");
            self.shown = false;
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.clear();
    }
}

static CAUGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_ctrl_c(_: libc::c_int) {
    CAUGHT.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Ctrl-C ends a wait instead of the program, until this is dropped. It holds what Ctrl-C did
/// before.
pub struct CtrlC(libc::sighandler_t);

impl CtrlC {
    pub fn catch() -> CtrlC {
        CAUGHT.store(false, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: the handler only stores into an atomic, which is async-signal-safe.
        CtrlC(unsafe { libc::signal(libc::SIGINT, on_ctrl_c as *const () as libc::sighandler_t) })
    }
    pub fn caught() -> bool {
        CAUGHT.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for CtrlC {
    fn drop(&mut self) {
        // SAFETY: back to the action from before `catch`.
        unsafe {
            libc::signal(libc::SIGINT, self.0);
        }
    }
}

/// The newest published pre-release named dev-<12 hex digits> in a list of releases: its tag,
/// and its title when it is a version. Newest is the highest version in the title, then the
/// latest publication; GitHub's order of the list is no order (a release made as a draft and
/// published later is listed where its draft was).
pub fn newest_dev(list: &serde_json::Value) -> Option<(String, Option<String>)> {
    list.as_array()?
        .iter()
        .filter_map(|r| {
            let t = r.get("tag_name")?.as_str()?;
            let pre = r.get("prerelease")?.as_bool()?;
            let draft = r.get("draft").and_then(|d| d.as_bool()).unwrap_or(false);
            let digits = t.strip_prefix("dev-")?;
            let title = r.get("name").and_then(|n| n.as_str());
            let version = title.and_then(|n| semver::Version::parse(n).ok());
            let published = r
                .get("published_at")
                .and_then(|p| p.as_str())
                .unwrap_or("")
                .to_string();
            (pre && !draft
                && digits.len() == 12
                && digits.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
            .then(|| {
                (
                    (version.clone(), published),
                    (
                        t.to_string(),
                        version.map(|_| title.unwrap_or("").to_string()),
                    ),
                )
            })
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, found)| found)
}

/// What the build provenance of `build` must say beyond the repository: the workflow that signed
/// it, from which ref (and for a development build, which commit), on a runner GitHub hosts. A
/// release: release.yml at its tag; a development build: dev.yml on the default branch.
pub fn signed_by(repo: &str, build: &Build) -> Vec<String> {
    let mut a: Vec<String> = match build {
        Build::Release(tag) => vec![
            "--signer-workflow".into(),
            format!("{repo}/.github/workflows/release.yml"),
            "--source-ref".into(),
            format!("refs/tags/{tag}"),
        ],
        Build::Dev(c) => vec![
            "--signer-workflow".into(),
            format!("{repo}/.github/workflows/dev.yml"),
            "--source-ref".into(),
            "refs/heads/main".into(),
            "--source-digest".into(),
            c.clone(),
        ],
    };
    a.push("--deny-self-hosted-runners".into());
    a
}

/// The commit of the development build `tag` for `target`, from its SHA256SUMS.
fn commit_of_dev(tag: &str, target: &str) -> Result<String, String> {
    let (base, _) = base();
    let url = format!("{base}/download/{tag}/SHA256SUMS");
    let sums = curl(&[&url]).map_err(|e| format!("could not download {url}: {e}"))?;
    dev_commit_in(&String::from_utf8_lossy(&sums), target)
        .filter(|c| dev_release_tag(c) == tag)
        .ok_or_else(|| format!("{url} lists no development build for {target} of its commit"))
}

/// The full commit of the development build that `given` names (its first 12 hexadecimal digits
/// or more), from its pre-release: the build must still be published.
pub fn dev_commit_of(given: &str, target: &str) -> Result<String, String> {
    let c = given.to_ascii_lowercase();
    if !(12..=40).contains(&c.len()) || !c.chars().all(|x| x.is_ascii_hexdigit()) {
        return Err(format!(
            "--dev {given}: name the build by its commit, 12 hexadecimal digits or more (as its pre-release dev-<commit> does)"
        ));
    }
    let tag = dev_release_tag(&c);
    let full = commit_of_dev(&tag, target).map_err(|e| {
        format!("no development build {tag} is published ({e}); the newest: runyard update --dev")
    })?;
    if full.starts_with(&c) {
        Ok(full)
    } else {
        Err(format!("{tag} is the build of {full}, not of {given}"))
    }
}

/// The commit of the newest development build for `target`.
pub fn dev_commit(target: &str) -> Result<String, String> {
    Ok(dev_newest(target)?.0)
}

/// The commit of the newest development build for `target`, and its version when GitHub's
/// title gives it.
pub fn dev_newest(target: &str) -> Result<(String, Option<String>), String> {
    let (tag, title) = latest_dev()?;
    Ok((commit_of_dev(&tag, target)?, title))
}

/// [`dev_newest`], telling apart none published (Ok(None)) and no answer (Err).
pub fn dev_newest_answer(target: &str) -> Result<Option<(String, Option<String>)>, String> {
    match latest_dev_answer()? {
        Some((tag, title)) => Ok(Some((commit_of_dev(&tag, target)?, title))),
        None => Ok(None),
    }
}

/// How a person reads a build: its version and short commit (0.22.0-DEV.10 (e574e50)) when the
/// version is known, else the tag (v0.21.1) or "dev build" and the short commit.
pub fn shown(build: &Build, version: Option<&str>) -> String {
    match (build, version) {
        (Build::Dev(c), Some(v)) => format!("{} ({})", v.trim_start_matches('v'), short(c)),
        (Build::Release(t), _) => t.trim_start_matches('v').to_string(),
        (b, None) => b.label(),
    }
}

/// What a program's --version says, as a person reads it: "runyard 0.22.0-DEV.7 (483e2cd, dev
/// build)" is 0.22.0-DEV.7 (483e2cd). "dev build" stays where the version does not say it (a
/// release pull request's commit, built before its tag).
pub fn version_name(says: &str) -> String {
    let v = says.trim();
    let v = v.strip_prefix("runyard ").unwrap_or(v);
    match v.split_once(' ') {
        Some((ver, rest)) if ver.contains("-DEV") => {
            format!("{ver} {}", rest.replace(", dev build)", ")"))
        }
        _ => v.to_string(),
    }
}

/// Whether a download is checked against its build provenance too (always, but in a test).
pub fn checks_provenance() -> bool {
    base().1
}

/// What this program gives a host: its own release, or, as a development build, the published
/// development build of the commit it was built from (a host never builds runyard). Err says why
/// not: no development build of its commit is published (only the newest is kept).
pub fn own_build() -> Result<Build, String> {
    if is_release_build() {
        return Ok(Build::Release(own_tag()));
    }
    let me = env!("RUNYARD_VERSION_LONG");
    let mine = crate::cli::update::BUILT_FROM;
    if valid_commit(mine) && commit_of_dev(&dev_release_tag(mine), HOST_TARGET).is_ok() {
        return Ok(Build::Dev(mine.to_string()));
    }
    let newest = dev_commit(HOST_TARGET)
        .map(|c| format!("the newest is {}", short(&c)))
        .unwrap_or_else(|e| e);
    Err(format!(
        "this runyard is a development build ({me}) whose build is not published ({newest}), so there is none of it to give the host. \
         Take the newest first (runyard update --dev), or the latest release (runyard update)"
    ))
}

/// Is `t` a tag vX.Y.Z?
/// The tag of a release a person names: X.Y.Z, the way runyard writes it, or vX.Y.Z, its tag.
pub fn tag_of(given: &str) -> Option<String> {
    let t = given.trim();
    let tag = if t.starts_with('v') {
        t.to_string()
    } else {
        format!("v{t}")
    };
    valid_tag(&tag).then_some(tag)
}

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
            "cannot tell the latest release of {} (got '{t}'); name one with --release X.Y.Z",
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
    pub build: Build,
    /// The archive file name: runyard-<tag>-<target>.tar.gz, runyard-dev-<commit>-<target>.tar.gz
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
    fetch_build(&Build::Release(tag.to_string()), target, say)
}

/// Download the archive of `target` of `build` and check it. `say` reports progress.
pub fn fetch_build(build: &Build, target: &str, say: &dyn Fn(&str)) -> Result<Fetched, String> {
    fetch_build_with(build, target, None, say)
}

/// fetch_build, with `gh_token` for gh (on a host: its read token; gh is not signed in there).
pub fn fetch_build_with(
    build: &Build,
    target: &str,
    gh_token: Option<&str>,
    say: &dyn Fn(&str),
) -> Result<Fetched, String> {
    let dev_tag = match build {
        Build::Dev(c) => dev_release_tag(c),
        Build::Release(_) => String::new(),
    };
    let tag = match build {
        Build::Release(t) => t.as_str(),
        Build::Dev(c) if valid_commit(c) => dev_tag.as_str(),
        Build::Dev(c) => return Err(format!("'{c}' is not a commit")),
    };
    let (base, provenance) = base();
    let dir = private_dir(tag, target)?;
    let archive = format!("{}.tar.gz", build.name(target));
    let f = Fetched {
        dir: dir.clone(),
        build: build.clone(),
        archive: archive.clone(),
        program: PathBuf::new(),
        version: String::new(),
    };
    let url = |name: &str| format!("{base}/download/{tag}/{name}");
    let get = |name: &str| -> Result<Vec<u8>, String> {
        curl(&[&url(name)]).map_err(|e| format!("could not download {}: {e}", url(name)))
    };
    let sums = String::from_utf8_lossy(&get("SHA256SUMS").map_err(|e| match build {
        Build::Dev(c) => format!(
            "the development build of {} is no longer published (only the newest is kept; take it with runyard update --dev): {e}",
            short(c)
        ),
        Build::Release(_) => e,
    })?)
    .to_string();
    let bytes = get(&archive)?;
    accept(f, &sums, &bytes, provenance, gh_token, say)
}

/// A build your machine delivered to directory `from` (the archive and SHA256SUMS, as
/// downloaded), copied into a directory of this program's own before anything reads it, and
/// checked as a download is: SHA-256, the build provenance where `gh_token` lets gh verify it
/// (else it was verified on the machine that delivered it, and `say` tells so), unpacked.
pub fn take_delivered(
    from: &Path,
    build: &Build,
    target: &str,
    gh_token: Option<&str>,
    say: &dyn Fn(&str),
) -> Result<Fetched, String> {
    let dir = private_dir(&build.token(), target)?;
    let archive = format!("{}.tar.gz", build.name(target));
    let read = |n: &str| {
        fs::read(from.join(n)).map_err(|e| format!("cannot read {}: {e}", from.join(n).display()))
    };
    let r = (|| {
        let sums = String::from_utf8_lossy(&read("SHA256SUMS")?).to_string();
        let bytes = read(&archive)?;
        let f = Fetched {
            dir: dir.clone(),
            build: build.clone(),
            archive: archive.clone(),
            program: PathBuf::new(),
            version: String::new(),
        };
        let (_, provenance) = base();
        if provenance && gh_token.is_none() {
            say(&format!(
                "{archive}: build provenance verified on the machine that delivered it (this host has no read token for gh)"
            ));
        }
        accept(
            f,
            &sums,
            &bytes,
            provenance && gh_token.is_some(),
            gh_token,
            say,
        )
    })();
    if r.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    r
}

/// A new directory only this user can write to and read, for one build.
fn private_dir(tag: &str, target: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = std::env::temp_dir().join(format!(
        "runyard-release-{}-{}",
        std::process::id(),
        sha256_hex(format!("{tag}{target}{:?}", std::time::SystemTime::now()).as_bytes())
            .get(..8)
            .unwrap_or("0")
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Check `bytes` (the archive of `f`) against `sums`, its build provenance when `provenance`,
/// and unpack it into `f.dir`.
fn accept(
    mut f: Fetched,
    sums: &str,
    bytes: &[u8],
    provenance: bool,
    gh_token: Option<&str>,
    say: &dyn Fn(&str),
) -> Result<Fetched, String> {
    let dir = f.dir.clone();
    let build = f.build.clone();
    let build = &build;
    let archive = f.archive.clone();
    let tag = build.token();
    let name = archive.trim_end_matches(".tar.gz").to_string();
    let want = listed_sum(sums, &archive)
        .ok_or_else(|| format!("SHA256SUMS of {tag} lists no {archive}"))?;
    let got = sha256_hex(bytes);
    if got != want {
        return Err(format!(
            "SHA-256 of {archive} is {got}, SHA256SUMS says {want}"
        ));
    }
    let path = dir.join(&archive);
    fs::write(&path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    fs::write(dir.join("SHA256SUMS"), sums.as_bytes())
        .map_err(|e| format!("cannot write SHA256SUMS: {e}"))?;
    say(&format!("{archive}: SHA-256 matches SHA256SUMS"));
    if provenance {
        let p = path.to_string_lossy().to_string();
        let r = repo();
        let mut args: Vec<String> = ["attestation", "verify", &p, "--repo", &r]
            .iter()
            .map(|x| x.to_string())
            .collect();
        args.extend(signed_by(&r, build));
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut gh = Captured::gh(&a);
        if let Some(t) = gh_token {
            // a service has no HOME for gh's files and its Sigstore cache: the private directory
            gh = gh
                .env("GH_TOKEN", t)
                .env("GH_CONFIG_DIR", &dir.join("gh").to_string_lossy())
                .env("HOME", &dir.to_string_lossy());
        }
        let o = gh
            .output()
            .map_err(|e| format!("cannot run gh to verify the build provenance: {e}"))?;
        if !o.status.success() {
            return Err(format!(
                "the build provenance of {archive} does not verify ({}): {}",
                a.join(" "),
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        say(&match build {
            Build::Release(_) => {
                format!("{archive}: built by the release workflow of {r} (provenance verified)")
            }
            Build::Dev(c) => format!(
                "{archive}: built by the dev workflow of {r} from main at {} (provenance verified)",
                short(c)
            ),
        });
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
    let program = unpacked.join(&name).join("runyard");
    if !program.is_file() {
        return Err(format!("{archive} has no {name}/runyard"));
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

/// Is `version` the development build of `commit`: a version, then the commit and "dev build"
/// (runyard 0.21.0-DEV (abc1234, dev build)). The version is a pre-release except on the commit
/// of a release pull request (runyard 0.21.0 (abc1234, dev build)), built before its tag.
pub fn is_dev_of(version: &str, commit: &str) -> bool {
    let Some(rest) = version.trim().strip_prefix("runyard ") else {
        return false;
    };
    let Some((v, tail)) = rest.split_once(' ') else {
        return false;
    };
    semver::Version::parse(v).is_ok()
        && commit.len() >= 7
        && tail == format!("({}, dev build)", short(commit))
}

/// Run the fetched program (this machine's platform only) and check that it is the build.
pub fn check_runs(f: &mut Fetched) -> Result<(), String> {
    let o = Captured::program(&f.program.to_string_lossy(), &["--version"])
        .output()
        .map_err(|e| format!("the downloaded runyard does not run here: {e}"))?;
    let v = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let ok = match &f.build {
        Build::Release(t) => is_release_of(&v, t),
        Build::Dev(c) => is_dev_of(&v, c),
    };
    if !o.status.success() || !ok {
        return Err(match &f.build {
            Build::Release(t) => {
                format!("the downloaded runyard says '{v}', not the release build of {t}")
            }
            Build::Dev(c) => format!(
                "the downloaded runyard says '{v}', not the development build of {}",
                short(c)
            ),
        });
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
    fn the_provenance_names_the_workflow_and_the_ref_of_the_build() {
        let a = signed_by("o/r", &Build::Release("v1.2.3".into())).join(" ");
        assert_eq!(
            a,
            "--signer-workflow o/r/.github/workflows/release.yml --source-ref refs/tags/v1.2.3 --deny-self-hosted-runners"
        );
        let c = "0123456789abcdef0123456789abcdef01234567";
        let a = signed_by("o/r", &Build::Dev(c.into())).join(" ");
        assert_eq!(
            a,
            format!(
                "--signer-workflow o/r/.github/workflows/dev.yml --source-ref refs/heads/main --source-digest {c} --deny-self-hosted-runners"
            )
        );
    }

    #[test]
    fn a_release_is_named_with_or_without_its_v() {
        assert_eq!(tag_of("0.21.1").as_deref(), Some("v0.21.1"));
        assert_eq!(tag_of("v0.21.1").as_deref(), Some("v0.21.1"));
        assert_eq!(tag_of("0.21"), None);
        assert_eq!(tag_of("vv0.21.1"), None);
    }

    #[test]
    fn a_build_of_the_default_branch_that_is_being_made_is_waited_for() {
        let head = "29925b571130aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let runs = |v: serde_json::Value| serde_json::json!({ "workflow_runs": v });
        let now = 1_000_000;
        // published already
        assert_eq!(
            main_dev_of(head, &runs(serde_json::json!([])), "dev-29925b571130", now),
            MainDev::Published
        );
        // its Lint runs (begun 2 minutes ago)
        let lint = serde_json::json!([{ "id": 7, "name": "Lint", "status": "in_progress", "created_at": "1970-01-12T13:44:40Z", "html_url": "https://github.com/o/r/actions/runs/7" }]);
        assert_eq!(
            main_dev_of(head, &runs(lint), "dev-3f547efa2b75", now),
            MainDev::Pending {
                commit: head.into(),
                since: 120,
                run: Some(RunRef {
                    id: 7,
                    workflow: "Lint".into(),
                    url: Some("https://github.com/o/r/actions/runs/7".into()),
                    status: "in_progress".into(),
                    conclusion: None,
                }),
                phase: "Lint runs".into(),
            }
        );
        // Lint passed, the build has not begun yet
        let passed = serde_json::json!([{ "name": "Lint", "status": "completed", "conclusion": "success", "created_at": "1970-01-12T13:44:40Z" }]);
        assert!(matches!(
            main_dev_of(head, &runs(passed), "dev-3f547efa2b75", now),
            MainDev::Pending { .. }
        ));
        // Lint failed: no build will come
        let failed = serde_json::json!([{ "name": "Lint", "status": "completed", "conclusion": "failure", "created_at": "1970-01-12T13:44:40Z" }]);
        assert_eq!(
            main_dev_of(head, &runs(failed), "dev-3f547efa2b75", now),
            MainDev::NotMade {
                commit: head.into(),
                why: "its checks ended: failure".into()
            }
        );
        // the build ended without publishing
        let built = serde_json::json!([
            { "name": "Lint", "status": "completed", "conclusion": "success", "created_at": "1970-01-12T13:44:40Z" },
            { "name": "Development build", "status": "completed", "conclusion": "failure", "created_at": "1970-01-12T13:44:40Z" }
        ]);
        assert_eq!(
            main_dev_of(head, &runs(built), "dev-3f547efa2b75", now),
            MainDev::NotMade {
                commit: head.into(),
                why: "its build ended: failure".into()
            }
        );
        // the build was cancelled (a job that found no machine): it is likely run again
        let cancelled = serde_json::json!([
            { "name": "Lint", "status": "completed", "conclusion": "success", "created_at": "1970-01-12T13:44:40Z" },
            { "name": "Development build", "status": "completed", "conclusion": "cancelled", "created_at": "1970-01-12T13:44:40Z" }
        ]);
        assert!(matches!(
            main_dev_of(head, &runs(cancelled), "dev-3f547efa2b75", now),
            MainDev::Pending { .. }
        ));
        let again = serde_json::json!([
            { "name": "Lint", "status": "completed", "conclusion": "success", "created_at": "1970-01-12T13:44:40Z" },
            { "name": "Development build", "status": "queued", "created_at": "1970-01-12T13:44:40Z" }
        ]);
        assert!(matches!(
            main_dev_of(head, &runs(again), "dev-3f547efa2b75", now),
            MainDev::Pending { .. }
        ));
    }

    #[test]
    fn where_a_run_is_is_said_as_github_reports_it() {
        let run = |status: &str, conclusion: Option<&str>| RunRef {
            id: 1,
            workflow: "Development build".into(),
            url: None,
            status: status.into(),
            conclusion: conclusion.map(str::to_string),
        };
        assert_eq!(
            phase_of(&run("queued", None), None),
            "Development build is queued (GitHub has not started it on a machine yet)"
        );
        assert_eq!(
            phase_of(&run("completed", Some("cancelled")), None),
            "Development build was cancelled; waiting in case it is run again"
        );
        // its jobs not known: its status only, nothing guessed
        assert_eq!(
            phase_of(&run("in_progress", None), None),
            "Development build runs"
        );
        let jobs = serde_json::json!({ "jobs": [
            { "name": "what to build", "status": "completed", "steps": [] },
            { "name": "build x86_64-unknown-linux-musl", "status": "in_progress", "steps": [
                { "name": "Set up job", "status": "completed" },
                { "name": "Checkout", "status": "completed" },
                { "name": "Build", "status": "in_progress" },
                { "name": "Package", "status": "queued" }
            ]},
            { "name": "build aarch64-apple-darwin", "status": "in_progress", "steps": [] },
            { "name": "publish", "status": "queued", "steps": [] }
        ]});
        assert_eq!(
            phase_of(&run("in_progress", None), Some(&jobs)),
            "Development build, job build x86_64-unknown-linux-musl, step 3 of 4 (Build) and 1 more job running (1 of 4 jobs done)"
        );
        // between two jobs
        let between = serde_json::json!({ "jobs": [
            { "name": "what to build", "status": "completed", "steps": [] },
            { "name": "publish", "status": "queued", "steps": [] }
        ]});
        assert_eq!(
            phase_of(&run("in_progress", None), Some(&between)),
            "Development build: no job runs at this moment (1 of 2 jobs done)"
        );
    }

    #[test]
    fn a_build_run_that_an_earlier_commits_checks_started_is_not_this_commits() {
        // A was pushed, then B; A's Lint ended after B reached the branch, so the build it
        // started ran at B, saw that CI had passed A, and ended without building. GitHub lists
        // that run under B. B's Lint has passed since; B's own build run is not there yet.
        let head = "29925b571130aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let now = 1_000_000;
        let runs = serde_json::json!({ "workflow_runs": [
            { "name": "Development build", "status": "completed", "conclusion": "success",
              "created_at": "1970-01-12T13:44:00Z", "updated_at": "1970-01-12T13:44:30Z" },
            { "name": "Lint", "status": "completed", "conclusion": "success",
              "created_at": "1970-01-12T13:40:00Z", "updated_at": "1970-01-12T13:45:10Z" }
        ]});
        assert!(
            matches!(
                main_dev_of(head, &runs, "dev-3f547efa2b75", now),
                MainDev::Pending { .. }
            ),
            "{:?}",
            main_dev_of(head, &runs, "dev-3f547efa2b75", now)
        );
        // the same run, skipped as a whole (dev.yml since it no longer starts for another
        // commit): not B's build either
        let skipped = serde_json::json!({ "workflow_runs": [
            { "name": "Development build", "status": "completed", "conclusion": "skipped",
              "created_at": "1970-01-12T13:46:00Z", "updated_at": "1970-01-12T13:46:01Z" },
            { "name": "Lint", "status": "completed", "conclusion": "success",
              "created_at": "1970-01-12T13:40:00Z", "updated_at": "1970-01-12T13:45:10Z" }
        ]});
        assert!(matches!(
            main_dev_of(head, &skipped, "dev-3f547efa2b75", now),
            MainDev::Pending { .. }
        ));
        // a build run that B's own Lint started (after it ended) and that published nothing,
        // as for a release commit: no build comes
        let own = serde_json::json!({ "workflow_runs": [
            { "name": "Development build", "status": "completed", "conclusion": "success",
              "created_at": "1970-01-12T13:45:12Z", "updated_at": "1970-01-12T13:45:40Z" },
            { "name": "Lint", "status": "completed", "conclusion": "success",
              "created_at": "1970-01-12T13:40:00Z", "updated_at": "1970-01-12T13:45:10Z" }
        ]});
        assert_eq!(
            main_dev_of(head, &own, "dev-3f547efa2b75", now),
            MainDev::NotMade {
                commit: head.into(),
                why: "no build was made for it".into()
            }
        );
    }

    #[test]
    fn what_github_did_not_answer_is_not_taken_for_a_published_build() {
        let head = "29925b571130aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let now = 1_000_000;
        // no answer for the branch's newest commit
        let mut down = |_: &str| -> Result<serde_json::Value, String> { Err("HTTP 403".into()) };
        assert_eq!(
            main_dev_with("dev-3f547efa2b75", &mut down, now),
            MainDev::Unknown {
                commit: None,
                why: "HTTP 403".into()
            }
        );
        // an answer without a commit
        let mut odd = |_: &str| -> Result<serde_json::Value, String> { Ok(serde_json::json!({})) };
        assert!(matches!(
            main_dev_with("dev-3f547efa2b75", &mut odd, now),
            MainDev::Unknown { commit: None, .. }
        ));
        // the commit, but no answer for its runs
        let mut half = |path: &str| -> Result<serde_json::Value, String> {
            if path.contains("/commits/") {
                Ok(serde_json::json!({ "sha": head }))
            } else {
                Err("HTTP 429".into())
            }
        };
        assert_eq!(
            main_dev_with("dev-3f547efa2b75", &mut half, now),
            MainDev::Unknown {
                commit: Some(head.into()),
                why: "HTTP 429".into()
            }
        );
        // its build is published: the runs are not needed
        let mut done = |path: &str| -> Result<serde_json::Value, String> {
            if path.contains("/commits/") {
                Ok(serde_json::json!({ "sha": head }))
            } else {
                Err("not asked".into())
            }
        };
        assert_eq!(
            main_dev_with("dev-29925b571130", &mut done, now),
            MainDev::Published
        );
    }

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
    fn a_development_build_is_told_by_its_commit() {
        let c = "0123456789abcdef0123456789abcdef01234567";
        assert!(is_dev_of("runyard 0.21.0-DEV (0123456, dev build)", c));
        // numbered as Julia's development builds are (build.rs)
        assert!(is_dev_of("runyard 0.21.0-DEV.42 (0123456, dev build)", c));
        assert!(!is_dev_of("runyard 0.21.0-DEV (0123457, dev build)", c));
        // the commit of a release pull request, built before its tag
        assert!(is_dev_of("runyard 0.21.0 (0123456, dev build)", c));
        assert!(
            !is_dev_of("runyard 0.21 (0123456, dev build)", c),
            "not a version"
        );
        assert!(
            !is_dev_of("runyard 0.21.0-DEV (0123456)", c),
            "a release build"
        );
        assert!(!is_release_of(
            "runyard 0.21.0-DEV (0123456, dev build)",
            "v0.21.0"
        ));
        let b = Build::Dev(c.into());
        assert_eq!(b.token(), format!("dev@{c}"));
        assert_eq!(
            b.name("x86_64-unknown-linux-musl"),
            format!("runyard-dev-{c}-x86_64-unknown-linux-musl")
        );
        assert_eq!(
            Build::Release("v0.21.0".into()).name("aarch64-apple-darwin"),
            "runyard-v0.21.0-aarch64-apple-darwin"
        );
        let sums = format!(
            "{}  runyard-dev-{c}-aarch64-apple-darwin.tar.gz\n{}  runyard-dev-{c}-x86_64-unknown-linux-musl.tar.gz\n",
            "a".repeat(64),
            "b".repeat(64)
        );
        assert_eq!(
            dev_commit_in(&sums, "x86_64-unknown-linux-musl"),
            Some(c.to_string())
        );
        assert_eq!(dev_commit_in(&sums, "riscv64"), None);
        assert_eq!(
            dev_commit_in(
                &format!("{}  runyard-dev-xyz-t.tar.gz\n", "a".repeat(64)),
                "t"
            ),
            None
        );
        assert!(!valid_commit("0123456"));
        assert_eq!(dev_release_tag(c), "dev-0123456789ab");
        let list = serde_json::json!([
            {"tag_name": "dev-ffffffffffff", "prerelease": true, "draft": true},
            {"tag_name": "dev", "prerelease": true, "draft": false},
            {"tag_name": "v0.21.0", "prerelease": false, "draft": false},
            {"tag_name": "dev-0123456789ab", "prerelease": true, "draft": false, "published_at": "2026-12-14T09:00:00Z"},
            {"tag_name": "dev-aaaaaaaaaaaa", "prerelease": true, "draft": false, "published_at": "2026-12-14T08:00:00Z"}
        ]);
        assert_eq!(
            newest_dev(&list).map(|(t, _)| t).as_deref(),
            Some("dev-0123456789ab")
        );
        assert_eq!(newest_dev(&serde_json::json!([])), None);
        let titled = serde_json::json!([
            {"tag_name": "dev-0123456789ab", "prerelease": true, "name": "0.22.0-DEV.10"}
        ]);
        assert_eq!(
            newest_dev(&titled),
            Some(("dev-0123456789ab".into(), Some("0.22.0-DEV.10".into())))
        );
        // GitHub's list in the order it was seen: a draft published later stays where it was
        // listed, so the newest is the highest version, wherever it is
        let seen = serde_json::json!([
            {"tag_name": "dev-cb49486ed7ce", "prerelease": true, "name": "0.22.0-DEV.32", "published_at": "2026-12-14T09:16:20Z"},
            {"tag_name": "dev-b8808bc1b467", "prerelease": true, "name": "0.22.0-DEV.30", "published_at": "2026-12-14T08:23:35Z"},
            {"tag_name": "dev-70827b12454a", "prerelease": true, "name": "0.22.0-DEV.33", "published_at": "2026-12-14T09:44:25Z"},
            {"tag_name": "dev-961b2138386f", "prerelease": true, "name": "0.22.0-DEV.9", "published_at": "2026-12-14T09:50:00Z"}
        ]);
        assert_eq!(
            newest_dev(&seen),
            Some(("dev-70827b12454a".into(), Some("0.22.0-DEV.33".into())))
        );
        // a new minor's first builds are newer than the old minor's last
        let next = serde_json::json!([
            {"tag_name": "dev-aaaaaaaaaaaa", "prerelease": true, "name": "0.22.0-DEV.99"},
            {"tag_name": "dev-bbbbbbbbbbbb", "prerelease": true, "name": "0.23.0-DEV.1"}
        ]);
        assert_eq!(
            newest_dev(&next).map(|(t, _)| t).as_deref(),
            Some("dev-bbbbbbbbbbbb")
        );
    }

    #[test]
    fn builds_are_named_as_a_person_reads_them() {
        let c = "e574e50c1f085ac414184f673b93e24c907a8691";
        assert_eq!(
            version_name("runyard 0.22.0-DEV.7 (483e2cd, dev build)"),
            "0.22.0-DEV.7 (483e2cd)"
        );
        assert_eq!(
            version_name("runyard 0.21.1 (f4dfa27)\n"),
            "0.21.1 (f4dfa27)"
        );
        // a release pull request's commit says it is a development build only in its tail
        assert_eq!(
            version_name("runyard 0.21.0 (abc1234, dev build)"),
            "0.21.0 (abc1234, dev build)"
        );
        let dev = Build::Dev(c.into());
        assert_eq!(
            shown(&dev, Some("0.22.0-DEV.10")),
            "0.22.0-DEV.10 (e574e50)"
        );
        assert_eq!(shown(&dev, None), "dev build e574e50");
        assert_eq!(shown(&Build::Release("v0.21.1".into()), None), "0.21.1");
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
