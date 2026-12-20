//! The job hooks, run by the runner as the instance user (ry-...) before and after every
//! job (ACTIONS_RUNNER_HOOK_JOB_STARTED / _COMPLETED in the runner's .env point at the one-line
//! scripts of the release, which run `runyard hook job-started|job-completed`).
//!
//! GitHub-hosted runners start every job on a fresh machine. To match that, everything that could
//! carry over between jobs is deleted, for all languages; the job-started hook also refuses code
//! from forks and public repositories, too little free disk space, and a runner without a seat.
//! It never waits.
//!
//! A job can set environment variables for these hooks (GITHUB_ENV, its own environment), so the
//! installed program takes its settings only from the root-owned config file and its user and home
//! from the passwd database; RUNYARD_TESTING is honoured only outside the installed locations.

use crate::host::{Paths, test_env, testing};
use crate::sys::Conf;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

static mut NAME: &str = "hook";

fn name() -> &'static str {
    // SAFETY: set once at the start, before any other thread exists.
    unsafe { NAME }
}

pub fn log(s: &str) {
    crate::host::say(&format!("runyard[{}]: {s}", name()));
}

/// Stop the hook (and so the job) with the reason. Nothing more is deleted.
pub fn die(s: &str) -> ! {
    crate::out::error(&format!("runyard[{}]: STOP: {s}", name()));
    std::process::exit(1);
}

pub fn user_name() -> Option<String> {
    if testing()
        && let Ok(u) = std::env::var("RUNYARD_TEST_USER")
    {
        return Some(u);
    }
    // SAFETY: getpwuid returns a pointer into static storage or null; we copy the name at once.
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if pw.is_null() {
            return None;
        }
        Some(CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned())
    }
}

/// The home directory of `user` in the passwd database (not $HOME, which a job can change).
pub fn passwd_home(user: &str) -> Option<PathBuf> {
    let c = CString::new(user).ok()?;
    // SAFETY: getpwnam returns a pointer into static storage or null; we copy the field at once.
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() {
            return None;
        }
        Some(PathBuf::from(
            CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned(),
        ))
    }
}

/// Settings from the root-owned file only.
fn load_conf(p: &Paths) -> Conf {
    let text = fs::read_to_string(&p.conf).unwrap_or_else(|e| {
        die(&format!(
            "cannot read config file {}: {e}",
            p.conf.display()
        ))
    });
    let c = Conf::parse(&text);
    if c.values.get("RUNYARD_ROOT").is_none_or(|v| v.is_empty()) {
        die(&format!("RUNYARD_ROOT is not set ({})", p.conf.display()));
    }
    c
}

pub struct Me {
    pub inst: String,
    pub home: PathBuf,
}

/// We run as the instance's user (ry-..., from its runner key) whose home
/// is RUNYARD_ROOT/<instance>. This guards against deleting the wrong tree; if it does not
/// hold, stop without deleting anything.
fn identity(conf: &Conf) -> Me {
    let user = user_name().unwrap_or_else(|| die("cannot determine the current user"));
    let home_raw = if testing() {
        PathBuf::from(std::env::var("HOME").unwrap_or_default())
    } else {
        passwd_home(&user).unwrap_or_else(|| die(&format!("{user} has no passwd entry")))
    };
    let inst = if user.starts_with(crate::runner_names::USER_PREFIX) {
        home_raw
            .file_name()
            .and_then(|f| f.to_str())
            .filter(|k| crate::target::valid_key(k) && crate::instance::user_of(k) == user)
            .map(String::from)
    } else {
        None
    }
    .unwrap_or_else(|| die(&format!("not running as a runner user of runyard: {user}")));
    let root = fs::canonicalize(conf.runner_root()).unwrap_or_else(|_| {
        die(&format!(
            "RUNYARD_ROOT does not exist: {}",
            conf.runner_root()
        ))
    });
    let home = fs::canonicalize(&home_raw).unwrap_or_else(|_| {
        die(&format!(
            "home directory does not exist: {}",
            home_raw.display()
        ))
    });
    if home != root.join(&inst) {
        die(&format!(
            "home directory {} is not {}",
            home.display(),
            root.join(&inst).display()
        ));
    }
    Me { inst, home }
}

/// Delete one entry (file, link or directory tree) without following links and without
/// crossing into another file system.
fn remove_entry(path: &Path, dev: u64) -> std::io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    if m.is_dir() {
        if m.dev() != dev {
            log(&format!(
                "not deleting {} (another file system)",
                path.display()
            ));
            return Ok(());
        }
        // remove_dir_all does not follow symbolic links (openat with O_NOFOLLOW).
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Delete every entry directly under `dir` except the names in `keep`. `dir` must be the home
/// directory or below it.
fn prune_except(me: &Me, dir: &Path, keep: &[&str]) {
    if !dir.is_dir() {
        return;
    }
    let real = fs::canonicalize(dir).unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    if !(real == me.home || real.starts_with(&me.home)) {
        die(&format!(
            "cleanup target is outside the home directory: {}",
            real.display()
        ));
    }
    let dev = fs::metadata(&real).map(|m| m.dev()).unwrap_or(0);
    let Ok(rd) = fs::read_dir(&real) else { return };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if keep.contains(&n.as_str()) {
            continue;
        }
        if let Err(err) = remove_entry(&e.path(), dev) {
            die(&format!("cannot delete {}: {err}", e.path().display()));
        }
    }
}

/// The home directory as on a fresh GitHub-hosted machine: only the runner, the work area and the
/// shell init files are kept. Language caches (~/.julia, ~/.cache, ~/.cargo, ...) are deleted;
/// workflows use caching actions for speed, as on GitHub-hosted runners.
fn reset_home(me: &Me) {
    prune_except(
        me,
        &me.home.clone(),
        &[
            "actions-runner",
            "work",
            ".bashrc",
            ".profile",
            ".bash_logout",
        ],
    );
}

/// Delete the top-level entries this user owns in /tmp, /var/tmp and /dev/shm (the service has
/// PrivateTmp=yes, so /tmp and /var/tmp are its own and persist until it restarts).
fn clean_tmp() {
    let dirs: Vec<PathBuf> = match test_env("RUNYARD_TEST_TMPDIRS") {
        Some(v) => v.split_whitespace().map(PathBuf::from).collect(),
        None => ["/tmp", "/var/tmp", "/dev/shm"]
            .iter()
            .map(PathBuf::from)
            .collect(),
    };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    for d in dirs {
        let Ok(dev) = fs::metadata(&d).map(|m| m.dev()) else {
            continue;
        };
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if fs::symlink_metadata(e.path()).is_ok_and(|m| m.uid() == uid) {
                let _ = remove_entry(&e.path(), dev);
            }
        }
    }
}

/// Whole GiB from KiB, rounded down (df -B1G rounds up, which once let a job start below the
/// minimum).
pub fn gib_floor_from_kib(kib: u64) -> u64 {
    kib / 1_048_576
}

fn free_gib(path: &Path) -> Option<u64> {
    crate::sys::disk_space(path).map(|(free, _)| gib_floor_from_kib(free / 1024))
}

/// Fork code must not run here. The event name alone is not enough: workflow_run, issue_comment
/// and others can carry a fork's pull request too. So every head repository named in the event
/// payload must be this repository, whatever the event. Err is the reason to refuse.
pub fn fork_check(event: &str, repo: &str, payload: Option<&str>) -> Result<(), String> {
    let is_pr = matches!(
        event,
        "pull_request"
            | "pull_request_target"
            | "pull_request_review"
            | "pull_request_review_comment"
    );
    let undeterminable = "could not determine whether it comes from a fork. Not running";
    let v: Option<serde_json::Value> = match payload {
        None if is_pr => {
            return Err(format!(
                "cannot read the pull request event (GITHUB_EVENT_PATH); {undeterminable}"
            ));
        }
        None => None,
        Some(t) => Some(
            serde_json::from_str(t)
                .map_err(|_| format!("cannot parse the event payload; {undeterminable}"))?,
        ),
    };
    let Some(v) = v else { return Ok(()) };
    let pr_head = v
        .pointer("/pull_request/head/repo/full_name")
        .and_then(|x| x.as_str());
    let wr_head = v
        .pointer("/workflow_run/head_repository/full_name")
        .and_then(|x| x.as_str());
    if is_pr && pr_head.is_none_or(str::is_empty) {
        return Err(format!(
            "head repository name is empty (fork deleted?); {undeterminable}"
        ));
    }
    for h in [pr_head, wr_head].into_iter().flatten() {
        if !h.is_empty() && h != repo {
            return Err(format!(
                "code from another repository ({h}, a fork?) does not run on this runner (event {event}). Use a GitHub-hosted runner, or open the PR from a branch of the same repository"
            ));
        }
    }
    let fork = [
        v.pointer("/pull_request/head/repo/fork"),
        v.pointer("/workflow_run/head_repository/fork"),
    ]
    .into_iter()
    .flatten()
    .any(|f| f.as_bool() == Some(true));
    if fork {
        return Err(format!(
            "the event comes from a fork (event {event}); not running on this runner"
        ));
    }
    Ok(())
}

/// Public repositories do not use these runners: anyone could change what runs here. Runners
/// are only registered to private repositories (sync and add check it), but a repository can be
/// made public later, so the hook checks the event too. Err is the reason to refuse; an event
/// that does not say is refused as well (fail closed).
pub fn public_check(payload: Option<&str>) -> Result<(), String> {
    let unknown = "the event does not say whether the repository is public. Not running";
    let Some(t) = payload else {
        return Err(unknown.into());
    };
    let v: serde_json::Value = serde_json::from_str(t).map_err(|_| {
        "cannot parse the event payload; could not determine whether the repository is public. Not running".to_string()
    })?;
    let private = v.pointer("/repository/private").and_then(|x| x.as_bool());
    let visibility = v.pointer("/repository/visibility").and_then(|x| x.as_str());
    if private == Some(false) || visibility == Some("public") {
        return Err(
            "the repository is public; jobs of public repositories do not run on this runner (anyone could change what runs here). Use a GitHub-hosted runner, or make the repository private"
                .into(),
        );
    }
    match (private, visibility) {
        (None, None) => Err(unknown.into()),
        _ => Ok(()),
    }
}

// ---- seats -------------------------------------------------------------------------------
// The limit on concurrent jobs is kept by seats (seats.rs): a runner is online only while it holds
// one. A job that reaches a runner without a seat is refused, as a last line in case the seats are
// ever wrong.

/// The runner unit this hook runs in (its subgroups are `listener` and `job`).
fn own_unit() -> Option<String> {
    if let Some(u) = test_env("RUNYARD_TEST_UNIT") {
        return Some(u);
    }
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    let unit = crate::host::master::job_cgroup::unit_of(Path::new(path));
    let name = unit.file_name()?.to_str()?.to_string();
    crate::instance::is_runner_unit(&name).then_some(name)
}

/// Ok when this job may run: there is no limit, or this runner holds a seat.
pub fn seat_held(conf: &Conf) -> Result<(), String> {
    let Some(limit) = crate::host::master::enabled(conf) else {
        log("no limit on concurrent jobs (max-concurrent-jobs 0)");
        return Ok(());
    };
    let Some(unit) = own_unit() else {
        return Err(format!(
            "could not tell which runner unit runs this job, so whether it holds one of this host's {limit} seats is unknown; not running. Admin: runyard doctor"
        ));
    };
    // the unit does not see the seats themselves: seat-check wrote this for its hooks. A unit
    // started by a release that did not hide them yet (it runs on across an update that does not
    // stop it) still sees its seat there.
    let seat = crate::host::master::job_files::file(crate::host::master::job_files::SEAT, &unit);
    let before = crate::host::master::seats::dir().join(format!("seat.{unit}"));
    if seat.is_file() || before.is_file() {
        log(&format!(
            "this runner holds one of this host's {limit} seats (max-concurrent-jobs)"
        ));
        Ok(())
    } else {
        Err(format!(
            "this runner ({unit}) holds none of this host's {limit} seats, so this job could run beyond the limit; not running. Re-run the job: it goes to a runner that is online with a seat. Admin: runyard status shows the seats"
        ))
    }
}

// ---- the hooks ------------------------------------------------------------------------------

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_default()
}

pub fn job_started() -> i32 {
    // SAFETY: single-threaded at this point.
    unsafe { NAME = "job-started" };
    let p = Paths::get();
    let conf = load_conf(&p);
    let me = identity(&conf);
    let q = |k: &str| {
        let v = env(k);
        if v.is_empty() { "?".to_string() } else { v }
    };
    // Where this job runs, in the job's log ("Set up runner"): the job's name may well say
    // ubuntu-latest (a matrix value, evaluated before any runner is chosen).
    let os = fs::read_to_string(crate::host::path_or(
        "RUNYARD_OS_RELEASE",
        "/etc/os-release",
    ))
    .ok()
    .and_then(|t| crate::sys::parse_kv(&t).remove("PRETTY_NAME"))
    .unwrap_or_else(|| "an unknown OS".into());
    log(&format!(
        "self-hosted: runner {} on {} ({os}), runyard {}",
        q("RUNNER_NAME"),
        crate::host::hostname(),
        env!("RUNYARD_VERSION_LONG")
    ));
    log(
        "this is not a GitHub-hosted machine, whatever the job's name says: its OS and tools are what the host's administrator installed",
    );
    log(&format!(
        "instance={} repo={} event={} workflow={} job={} run={}",
        me.inst,
        q("GITHUB_REPOSITORY"),
        q("GITHUB_EVENT_NAME"),
        q("GITHUB_WORKFLOW"),
        q("GITHUB_JOB"),
        q("GITHUB_RUN_ID")
    ));
    // a repository with lab runners stays private: say so where its README does not
    if crate::keep_private::read(&p.conf).contains(&env("GITHUB_REPOSITORY").to_ascii_lowercase()) {
        crate::out::data(&crate::keep_private::warning());
    }
    // jobs of this repository that GitHub has not handed to the idle runners here (stuck.rs):
    // what runyard-master passed on to this runner (job_files.rs)
    let stuck = crate::host::master::share::own_unit().map_or(vec![], |u| {
        crate::host::master::stuck::read(&crate::host::master::job_files::file(
            crate::host::master::job_files::STUCK,
            &u,
        ))
    });
    for w in crate::host::master::stuck::warnings(&stuck, &env("GITHUB_REPOSITORY")) {
        crate::out::data(&w);
    }
    // which run this is, for runyard-master to find the job on GitHub (job_link.rs)
    // _diag: the one place in the runner's directory a job may write (listener.rs)
    let _ = fs::create_dir_all(me.home.join("actions-runner/_diag"));
    let hint = me
        .home
        .join("actions-runner/_diag")
        .join(super::job_link::HINT);
    let _ = fs::remove_file(&hint);
    if let Some(t) = super::job_link::hint_text(
        &env("GITHUB_REPOSITORY"),
        &env("GITHUB_RUN_ID"),
        &env("GITHUB_RUN_ATTEMPT"),
    ) {
        let _ = fs::write(&hint, t);
    }
    let ev = env("GITHUB_EVENT_PATH");
    let payload = if ev.is_empty() {
        None
    } else {
        fs::read_to_string(&ev).ok()
    };
    if let Err(e) = fork_check(
        &q("GITHUB_EVENT_NAME"),
        &env("GITHUB_REPOSITORY"),
        payload.as_deref(),
    ) {
        die(&e);
    }
    if let Err(e) = public_check(payload.as_deref()) {
        die(&e);
    }
    let min = conf.min_free_gib_at(&me.home.join("work"));
    let free = free_gib(&me.home.join("work"))
        .unwrap_or_else(|| die("could not read free disk space. Not running"));
    if free < min {
        die(&format!(
            "free disk space {free} GiB is below the minimum {min} GiB. Admin: run sudo runyard host cleanup"
        ));
    }
    log(&format!("free disk space {free} GiB (minimum {min} GiB)"));
    // Also at the start, in case the previous job's cleanup did not run (power loss, kill, ...).
    // The work area is not touched here: the runner downloads actions before this hook.
    reset_home(&me);
    clean_tmp();
    log("emptied home and temp directories");
    // What the host lets this job use; the count of kills so far, for the end of the job.
    let gib = |b: u64| b as f64 / crate::host::master::share::GIB as f64;
    match (
        crate::host::master::share::own_memory_share(),
        crate::host::master::share::own_memory_limit(),
    ) {
        (Some(s), Some(m)) => log(&format!(
            "memory: {:.1} GiB is kept for this job; it may use up to {:.1} GiB while the other jobs do not need theirs. Beyond {:.1} GiB it is slowed when they do, and stopped only if they keep waiting for memory. Admin: runyard config get memory-per-job",
            gib(s),
            gib(m),
            gib(s)
        )),
        (None, Some(m)) => log(&format!(
            "this job may use up to {:.1} GiB of memory (enforced by the host; a process beyond it is killed). Admin: runyard config get memory-per-job",
            gib(m)
        )),
        _ => {}
    }
    // Only a message: the value comes from the environment, which the workflow can set.
    if let Ok(n) = std::env::var("RUNYARD_THREADS")
        && n.parse::<u32>().is_ok()
    {
        log(&format!(
            "threads: tools default to {n} here (JULIA_NUM_THREADS, OMP_NUM_THREADS, OPENBLAS_NUM_THREADS, RAYON_NUM_THREADS, ...), this host's CPUs divided by the jobs expected beside this one; a value in the workflow's env: wins"
        ));
    }
    let _ = fs::write(
        oom_file(&me),
        format!(
            "{}\n",
            crate::host::master::share::own_oom_kills().unwrap_or(0)
        ),
    );
    if let Err(e) = seat_held(&conf) {
        die(&e);
    }
    0
}

/// Where job-started notes how many processes of the unit had been killed for memory.
/// In the runner's own directory, which the cleanup keeps (only this user reads it).
fn oom_file(me: &Me) -> PathBuf {
    me.home.join("actions-runner/_diag").join(".runyard-oom")
}

/// Say so when the kernel killed a process of this job for exceeding its memory limit: the job's
/// own log then shows only a step that ended with "Killed" or exit code 137.
fn report_oom(me: &Me) {
    let f = oom_file(me);
    let before: Option<u64> = fs::read_to_string(&f)
        .ok()
        .and_then(|t| t.trim().parse().ok());
    let _ = fs::remove_file(&f);
    let (Some(before), Some(now)) = (before, crate::host::master::share::own_oom_kills()) else {
        return;
    };
    if now > before {
        let limit = crate::host::master::share::own_memory_limit().map_or(
            "its memory limit".to_string(),
            |b| {
                format!(
                    "its memory limit of {:.1} GiB",
                    b as f64 / crate::host::master::share::GIB as f64
                )
            },
        );
        log(&format!(
            "OUT OF MEMORY: the kernel killed {} process(es) of this job because the job exceeded {limit}. The limit is the memory this host gives its jobs. Use less memory (fewer parallel workers), or ask the admin: runyard config set memory-per-job <size>, or lower max-concurrent-jobs",
            now - before
        ));
    }
}

/// The Runner.Worker this hook runs under: the first ancestor of that name.
fn worker_pid() -> Option<u32> {
    if let Some(w) = test_env("RUNYARD_TEST_WORKER_PID") {
        return w.parse().ok();
    }
    let stat = |pid: u32| -> Option<(String, u32)> {
        let t = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // pid (comm) state ppid ...; comm may hold spaces and parentheses
        let (head, rest) = t.rsplit_once(')')?;
        let comm = head.split_once('(')?.1.to_string();
        Some((comm, rest.split_whitespace().nth(1)?.parse().ok()?))
    };
    let mut pid = stat(std::process::id())?.1;
    for _ in 0..8 {
        if pid <= 1 {
            return None;
        }
        let (comm, ppid) = stat(pid)?;
        if comm == "Runner.Worker" {
            return Some(pid);
        }
        pid = ppid;
    }
    None
}

/// If runyard-master stopped this job's steps for lack of memory, say so in the job's log, as an
/// error annotation of the job.
fn report_stopped() {
    let Some(unit) = crate::host::master::share::own_unit() else {
        return;
    };
    let Ok(t) = fs::read_to_string(crate::host::master::share::stopped_file(&unit)) else {
        return;
    };
    let mut lines = t.lines();
    let pid: Option<u32> = lines.next().and_then(|l| l.trim().parse().ok());
    if pid.is_none() || pid != worker_pid() {
        return;
    }
    let reason: String = lines.collect::<Vec<_>>().join(" ");
    log(&format!("STOPPED: {reason}"));
    crate::out::data(&format!("::error title=runyard stopped this job::{reason}"));
}

/// What the runner's own network refused during the job (job-network isolated), as one warning.
fn report_refused() {
    let Some(key) = crate::host::master::share::own_unit().and_then(|u| {
        u.strip_prefix(crate::runner_names::UNIT_PREFIX)
            .and_then(|r| r.strip_suffix(".service"))
            .map(String::from)
    }) else {
        return;
    };
    if let Some(line) = fs::read_to_string(crate::host::netns::refused_file(&key))
        .ok()
        .and_then(|t| crate::host::netns::refused_line(&t))
    {
        log(&line);
        crate::out::data(&line);
    }
}

pub fn job_completed() -> i32 {
    // SAFETY: single-threaded at this point.
    unsafe { NAME = "job-completed" };
    let p = Paths::get();
    let conf = load_conf(&p);
    let me = identity(&conf);
    report_stopped();
    report_oom(&me);
    report_refused();
    let _ = fs::remove_file(
        me.home
            .join("actions-runner/_diag")
            .join(super::job_link::HINT),
    );
    let work = me.home.join("work");
    let wr = match fs::canonicalize(&work) {
        Ok(w) if w.starts_with(&me.home) && w != me.home => w,
        _ => die(&format!(
            "work area {} is not under the home directory",
            work.display()
        )),
    };
    // 1-a. The workspace must be <work>/<repo>/<repo>, not _actions, _tool, _temp etc.
    let mut keep_repo = String::new();
    let ws = env("GITHUB_WORKSPACE");
    if !ws.is_empty() && Path::new(&ws).is_dir() {
        let ws_real = fs::canonicalize(&ws).unwrap_or_else(|e| die(&format!("{ws}: {e}")));
        let rel = ws_real
            .strip_prefix(&wr)
            .ok()
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_default();
        if rel.is_empty() || rel.starts_with('_') || !rel.contains('/') {
            die(&format!(
                "GITHUB_WORKSPACE ({}) is not <repo>/<repo> under {}; stopping without deleting",
                ws_real.display(),
                wr.display()
            ));
        }
        prune_except(&me, &ws_real, &[]);
        let (repo, rest) = rel.split_once('/').unwrap_or((&rel, ""));
        keep_repo = repo.to_string();
        let first = rest.split('/').next().unwrap_or("");
        prune_except(&me, &wr.join(repo), &[first]);
        log(&format!("emptied workspace: {}", ws_real.display()));
    } else {
        log("GITHUB_WORKSPACE unset or missing; could not identify the current workspace");
    }
    // 1-b. _temp: keep only _runner_file_commands, which the runner reads after this hook.
    prune_except(&me, &wr.join("_temp"), &["_runner_file_commands"]);
    // 1-c. The rest of the work area, except runner metadata and the workspace emptied above.
    let mut keep = vec!["_PipelineMapping", "_temp"];
    if !keep_repo.is_empty() {
        keep.push(&keep_repo);
    }
    prune_except(&me, &wr, &keep);
    log("deleted _tool, _actions and other workspaces from the work area");
    reset_home(&me);
    log("emptied home (kept only the runner, work area and shell init files)");
    clean_tmp();
    log("cleanup finished");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_down() {
        assert_eq!(gib_floor_from_kib(20_971_519), 19);
        assert_eq!(gib_floor_from_kib(20_971_520), 20);
    }

    #[test]
    fn public_repositories() {
        let public =
            r#"{"repository":{"full_name":"me/repo","private":false,"visibility":"public"}}"#;
        let private =
            r#"{"repository":{"full_name":"me/repo","private":true,"visibility":"private"}}"#;
        let internal = r#"{"repository":{"private":true,"visibility":"internal"}}"#;
        assert!(public_check(Some(public)).is_err());
        assert!(public_check(Some(r#"{"repository":{"private":false}}"#)).is_err());
        assert_eq!(public_check(Some(private)), Ok(()));
        assert_eq!(public_check(Some(internal)), Ok(()));
        // an event that does not say is refused
        assert!(public_check(Some("{}")).is_err());
        assert!(public_check(None).is_err());
        assert!(public_check(Some("{not json")).is_err());
    }

    #[test]
    fn forks() {
        let fork = r#"{"pull_request":{"head":{"repo":{"full_name":"someone/fork"}}}}"#;
        let same = r#"{"pull_request":{"head":{"repo":{"full_name":"me/repo"}}}}"#;
        assert!(fork_check("pull_request", "me/repo", Some(fork)).is_err());
        assert!(fork_check("pull_request", "me/repo", Some(same)).is_ok());
        assert!(fork_check("pull_request", "me/repo", None).is_err());
        assert!(fork_check("push", "me/repo", None).is_ok());
        let wr = r#"{"workflow_run":{"head_repository":{"full_name":"me/repo","fork":true}}}"#;
        assert!(fork_check("workflow_run", "me/repo", Some(wr)).is_err());
        assert!(fork_check("push", "me/repo", Some("{not json")).is_err());
    }
}
