//! The job hooks, run by the runner as the instance user (gha-<instance>) before and after every
//! job (ACTIONS_RUNNER_HOOK_JOB_STARTED / _COMPLETED in the runner's .env point at the one-line
//! scripts of the release, which run `runyard hook job-started|job-completed`).
//!
//! GitHub-hosted runners start every job on a fresh machine. To match that, everything that could
//! carry over between jobs is deleted, for all languages; the job-started hook also refuses code
//! from forks and too little free disk space, and waits for a job slot (at most
//! max-concurrent-jobs jobs at a time on this host).
//!
//! A job can set environment variables for these hooks (GITHUB_ENV, its own environment), so the
//! installed program takes its settings only from the root-owned config file and its user and home
//! from the passwd database; RUNYARD_TESTING is honoured only outside the installed locations.

use super::{Paths, test_env, testing};
use crate::sys::Conf;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

static mut NAME: &str = "hook";

fn name() -> &'static str {
    // SAFETY: set once at the start, before any other thread exists.
    unsafe { NAME }
}

pub fn log(s: &str) {
    super::say(&format!("runyard[{}]: {s}", name()));
}

/// Stop the hook (and so the job) with the reason. Nothing more is deleted.
pub fn die(s: &str) -> ! {
    eprintln!("runyard[{}]: STOP: {s}", name());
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
    pub user: String,
    pub inst: String,
    pub home: PathBuf,
}

/// We run as the instance's user (ry-... for a runner key, gha-<instance> before 0.10) whose home
/// is RUNYARD_ROOT/<instance>. This guards against deleting the wrong tree; if it does not
/// hold, stop without deleting anything.
fn identity(conf: &Conf) -> Me {
    let user = user_name().unwrap_or_else(|| die("cannot determine the current user"));
    let home_raw = if testing() {
        PathBuf::from(std::env::var("HOME").unwrap_or_default())
    } else {
        passwd_home(&user).unwrap_or_else(|| die(&format!("{user} has no passwd entry")))
    };
    let inst = if let Some(i) = user.strip_prefix("gha-") {
        crate::names::valid_legacy(i).then(|| i.to_string())
    } else if user.starts_with(crate::runner_name::USER_PREFIX) {
        home_raw
            .file_name()
            .and_then(|f| f.to_str())
            .filter(|k| crate::names::valid_key(k) && crate::instance::user_of(k) == user)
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
    Me { user, inst, home }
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
/// made public later, so the hook checks the event too. Err is the reason to refuse; Ok(Some) is
/// a note to log when the event does not say.
pub fn public_check(payload: Option<&str>) -> Result<Option<String>, String> {
    let unknown = "the event does not say whether the repository is public; relying on the check at registration";
    let Some(t) = payload else {
        return Ok(Some(unknown.into()));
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
    Ok(match (private, visibility) {
        (None, None) => Some(unknown.into()),
        _ => None,
    })
}

// ---- job slots ------------------------------------------------------------------------------
// Slots are the root-owned files /var/lib/runyard/slots/slot-1..16. A job holds a slot by
// holding flock(2) on one of them. The lock belongs to a small holder process that job-started
// leaves behind: it lives while the job's Runner.Worker lives, so the slot is freed when the job
// ends in any way (job-completed stops the holder; on a crash or cancel the holder sees the worker
// gone within 5 s; at the latest the kernel drops the lock when the holder dies). The records in
// /var/lib/runyard/jobs/ (mode 1777) are only for status and doctor.

const SLOT_FILES: u32 = 16;
const HOLDER: &str = "runyard-slot-holder";

fn slot_dirs() -> (PathBuf, PathBuf) {
    match test_env("RUNYARD_TEST_SLOTS") {
        Some(b) => (Path::new(&b).join("slots"), Path::new(&b).join("jobs")),
        None => (
            PathBuf::from(crate::slots::SLOT_DIR),
            PathBuf::from(crate::slots::JOB_DIR),
        ),
    }
}

fn comm_of(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim_end().to_string())
}

fn ppid_of(pid: u32) -> Option<u32> {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("PPid:").and_then(|v| v.trim().parse().ok()))
}

/// PID of the Runner.Worker process that runs this hook (an ancestor of this process).
fn worker_pid() -> Option<u32> {
    if let Some(w) = test_env("RUNYARD_TEST_WORKER_PID") {
        return w.parse().ok();
    }
    let mut pid = ppid_of(std::process::id())?;
    for _ in 0..8 {
        if pid <= 1 {
            return None;
        }
        if comm_of(pid).as_deref() == Some("Runner.Worker") {
            return Some(pid);
        }
        pid = ppid_of(pid)?;
    }
    None
}

fn owned_by_me(m: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    m.uid() == unsafe { libc::geteuid() }
}

/// Stop this user's holder left by an earlier job (normally already gone) and remove its record.
pub fn slot_release(user: &str) {
    let (_, jobs) = slot_dirs();
    let rec = jobs.join(format!("held-{user}"));
    let Ok(m) = fs::symlink_metadata(&rec) else {
        return;
    };
    if !m.is_file() {
        return;
    }
    // The directory is shared by all runner users. A record this user does not own was put there
    // by another instance: ignore it, and do not fail on it.
    if !owned_by_me(&m) {
        log(&format!(
            "WARNING: {} belongs to another user; ignored",
            rec.display()
        ));
        return;
    }
    let text = crate::instance::read_untrusted(&rec, 4096).unwrap_or_default();
    let mut w = text.split_whitespace();
    let pid = w.next().and_then(|p| p.parse::<i32>().ok());
    let slot = w.next().unwrap_or("?").to_string();
    if let Some(pid) = pid
        && pid > 1
        && super::proc_cmdline(pid as u32).is_some_and(|a| a.join(" ").contains(HOLDER))
    {
        // The holder leads its own process group (setsid).
        // SAFETY: plain kill of a process group, then of the process.
        unsafe {
            if libc::kill(-pid, libc::SIGTERM) != 0 {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        log(&format!("released job slot {slot}"));
    }
    let _ = fs::remove_file(&rec);
}

fn spawn_holder(fd: i32, worker: u32, comm: &str) -> std::io::Result<u32> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let mut c = std::process::Command::new(exe);
    c.arg0(HOLDER)
        .args(["hook", "slot-holder", &worker.to_string(), comm])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: only async-signal-safe calls (setsid, dup2, fcntl) between fork and exec.
    unsafe {
        c.pre_exec(move || {
            libc::setsid();
            if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0);
            } else if libc::dup2(fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(c.spawn()?.id())
}

/// The holder: keep descriptor 3 (the locked slot) open while the worker lives.
pub fn slot_holder(worker: u32, comm: &str) -> i32 {
    while comm_of(worker).as_deref() == Some(comm) {
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    0
}

/// Wait for a free slot and hold it. The limit exists for speed and must never fail a job:
/// whenever it cannot be applied, say so and let the job run without a slot.
/// The default wait for a job slot. A runner is online only while it has a slot (seats.rs), so a
/// job normally gets one at once; the wait covers the moment the previous job's slot is released.
pub const SLOT_WAIT_DEFAULT: u64 = 60;

/// Take a job slot for this job. Ok(()) when it has one (or there is no limit); Err(reason) when
/// none became free in time: the job is then refused (it would otherwise wait, counting against
/// its timeout, for a slot this host promised it would have).
pub fn slot_acquire(conf: &Conf, user: &str) -> Result<(), String> {
    let mut max: u32 = match conf.values.get("RUNYARD_MAX_CONCURRENT_JOBS") {
        None => 2,
        Some(v) => v.parse().unwrap_or_else(|_| {
            log(&format!(
                "WARNING: RUNYARD_MAX_CONCURRENT_JOBS must be a number (0 = no limit), not '{v}'; using 2"
            ));
            2
        }),
    };
    let wait: u64 = match conf.values.get("RUNYARD_SLOT_WAIT_SECONDS") {
        None => SLOT_WAIT_DEFAULT,
        Some(v) => v.parse().unwrap_or_else(|_| {
            log(&format!(
                "WARNING: RUNYARD_SLOT_WAIT_SECONDS must be a number of seconds, not '{v}'; using {SLOT_WAIT_DEFAULT}"
            ));
            SLOT_WAIT_DEFAULT
        }),
    };
    if max == 0 {
        log("no limit on concurrent jobs (RUNYARD_MAX_CONCURRENT_JOBS=0)");
        return Ok(());
    }
    if max > SLOT_FILES {
        log(&format!(
            "RUNYARD_MAX_CONCURRENT_JOBS={max} is above {SLOT_FILES}; using {SLOT_FILES}"
        ));
        max = SLOT_FILES;
    }
    let poll = if testing() {
        super::secs_or("RUNYARD_TEST_SLOT_POLL", 1.0)
    } else {
        2.0
    };
    let (slots, jobs) = slot_dirs();
    if !slots.is_dir() || !jobs.is_dir() {
        log(&format!(
            "WARNING: job slot directories {} and {} are missing; running without the limit on concurrent jobs. Admin: runyard update --host <host> --full",
            slots.display(),
            jobs.display()
        ));
        return Ok(());
    }
    let Some(worker) = worker_pid() else {
        log(
            "WARNING: could not find the Runner.Worker process of this job, so a job slot cannot be held; running without the limit on concurrent jobs",
        );
        return Ok(());
    };
    slot_release(user);
    let held = jobs.join(format!("held-{user}"));
    let waiting = jobs.join(format!("waiting-{user}"));
    for f in [&held, &waiting] {
        if let Ok(m) = fs::symlink_metadata(f)
            && (!owned_by_me(&m) || m.file_type().is_symlink())
        {
            log(&format!(
                "WARNING: {} belongs to another user; job slot records for {user} are not written",
                f.display()
            ));
        }
    }
    let Some(comm) = comm_of(worker) else {
        log(&format!(
            "WARNING: the Runner.Worker process of this job (PID {worker}) is gone; running without a job slot"
        ));
        return Ok(());
    };
    let start = super::uptime();
    let mut told: Option<f64> = None;
    loop {
        let now = super::uptime();
        // First come, first served: while an earlier job of any instance waits, leave the free
        // slot to it (flock itself does not queue fairly, and polling would let the luckiest win).
        let ahead = waiters_ahead(&jobs, user, start);
        for i in (1..=max).filter(|_| ahead == 0) {
            let f = slots.join(format!("slot-{i}"));
            let file = match fs::File::open(&f) {
                Ok(x) => x,
                Err(_) => {
                    log(&format!(
                        "WARNING: slot file {} cannot be opened; running without the limit on concurrent jobs. Admin: runyard update --host <host> --full",
                        f.display()
                    ));
                    let _ = fs::remove_file(&waiting);
                    return Ok(());
                }
            };
            // SAFETY: flock on a descriptor we own.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                match spawn_holder(file.as_raw_fd(), worker, &comm) {
                    Ok(pid) => {
                        let rec = format!(
                            "{pid} {i} {worker} {}\n",
                            super::now_utc("%Y-%m-%dT%H:%M:%SZ")
                        );
                        if fs::write(&held, rec).is_err() {
                            log(&format!(
                                "could not write {} (disk full?); the slot is held all the same",
                                held.display()
                            ));
                        }
                    }
                    Err(e) => {
                        log(&format!(
                            "WARNING: could not start the slot holder ({e}); running without a job slot"
                        ));
                        let _ = fs::remove_file(&waiting);
                        return Ok(());
                    }
                }
                drop(file);
                let _ = fs::remove_file(&waiting);
                let waited = (now - start) as u64;
                if waited > 0 {
                    log(&format!(
                        "got job slot {i} of {max} after waiting {waited} s"
                    ));
                } else {
                    log(&format!("job slot {i} of {max}"));
                }
                return Ok(());
            }
        }
        match told {
            None => {
                let _ = fs::write(
                    &waiting,
                    format!(
                        "{} {} {start:.6}\n",
                        std::process::id(),
                        super::now_utc("%Y-%m-%dT%H:%M:%SZ")
                    ),
                );
                let mut used: Vec<String> = fs::read_dir(&jobs)
                    .map(|d| {
                        d.flatten()
                            .filter_map(|e| {
                                e.file_name()
                                    .to_string_lossy()
                                    .strip_prefix("held-")
                                    .map(String::from)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                used.sort();
                let used = if used.is_empty() {
                    "by unknown processes".to_string()
                } else {
                    used.iter().map(|u| format!("{u} ")).collect()
                };
                log(&format!(
                    "all {max} job slots of this host are in use ({used}); waiting for one, at most {wait} s, then this job is refused (limit set by RUNYARD_MAX_CONCURRENT_JOBS in /etc/runyard/runyard.conf)"
                ));
                told = Some(0.0);
            }
            Some(t) if now - start - t >= 60.0 => {
                told = Some(now - start);
                log(&format!(
                    "still waiting for a job slot ({} s)",
                    (now - start) as u64
                ));
            }
            _ => {}
        }
        if now - start >= wait as f64 {
            let _ = fs::remove_file(&waiting);
            return Err(format!(
                "no job slot of this host became free within {wait} s (all {max} in use), so this job is refused rather than left waiting against its timeout. Re-run the job; it then goes to a runner with a free slot. (A runner is online only while it has a free slot, so this should not happen; admin: runyard doctor shows who holds the slots)"
            ));
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(poll));
    }
}

/// How many other jobs wait for a slot and came before us (`since`, seconds since boot). A
/// record counts only while its process is a job-started hook that still runs; records of
/// versions before 0.7.0 have no arrival time and count as earlier.
fn waiters_ahead(jobs: &Path, user: &str, since: f64) -> usize {
    let Ok(rd) = fs::read_dir(jobs) else { return 0 };
    let mine = format!("waiting-{user}");
    rd.flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("waiting-") && n != mine
        })
        .filter_map(|e| crate::instance::read_untrusted(&e.path(), 4096).ok())
        .filter(|t| {
            let mut w = t.split_whitespace();
            let pid = w.next().and_then(|p| p.parse::<u32>().ok());
            let ticket = w.nth(1).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
            pid.and_then(super::proc_cmdline)
                .is_some_and(|a| a.join(" ").contains("job-started"))
                && ticket < since
        })
        .count()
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
    log(&format!(
        "instance={} repo={} event={} workflow={} job={} run={}",
        me.inst,
        q("GITHUB_REPOSITORY"),
        q("GITHUB_EVENT_NAME"),
        q("GITHUB_WORKFLOW"),
        q("GITHUB_JOB"),
        q("GITHUB_RUN_ID")
    ));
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
    match public_check(payload.as_deref()) {
        Err(e) => die(&e),
        Ok(Some(note)) => log(&note),
        Ok(None) => {}
    }
    let min: u64 = conf
        .values
        .get("RUNYARD_MIN_FREE_GIB")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let free = free_gib(&me.home.join("work"))
        .unwrap_or_else(|| die("could not read free disk space. Not running"));
    if free < min {
        die(&format!(
            "free disk space {free} GiB is below the minimum {min} GiB. Admin: run sudo systemctl start runyard-cleanup.service"
        ));
    }
    log(&format!("free disk space {free} GiB (minimum {min} GiB)"));
    // Also at the start, in case the previous job's cleanup did not run (power loss, kill, ...).
    // The work area is not touched here: the runner downloads actions before this hook.
    reset_home(&me);
    clean_tmp();
    log("emptied home and temp directories");
    // What the host lets this job use; the count of kills so far, for the end of the job.
    let gib = |b: u64| b as f64 / super::share::GIB as f64;
    match (
        super::share::own_memory_share(),
        super::share::own_memory_limit(),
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
        oom_file(&me.user),
        format!("{}\n", super::share::own_oom_kills().unwrap_or(0)),
    );
    // Last, so that a job refused above never waits for a slot.
    if let Err(e) = slot_acquire(&conf, &me.user) {
        die(&e);
    }
    0
}

/// Where job-started notes how many processes of the unit had been killed for memory.
fn oom_file(user: &str) -> PathBuf {
    slot_dirs().1.join(format!("oom.{user}"))
}

/// Say so when the kernel killed a process of this job for exceeding its memory limit: the job's
/// own log then shows only a step that ended with "Killed" or exit code 137.
fn report_oom(user: &str) {
    let f = oom_file(user);
    let before: Option<u64> = fs::read_to_string(&f)
        .ok()
        .and_then(|t| t.trim().parse().ok());
    let _ = fs::remove_file(&f);
    let (Some(before), Some(now)) = (before, super::share::own_oom_kills()) else {
        return;
    };
    if now > before {
        let limit = super::share::own_memory_limit().map_or("its memory limit".to_string(), |b| {
            format!(
                "its memory limit of {:.1} GiB",
                b as f64 / super::share::GIB as f64
            )
        });
        log(&format!(
            "OUT OF MEMORY: the kernel killed {} process(es) of this job because the job exceeded {limit}. The limit is the memory this host gives its jobs. Use less memory (fewer parallel workers), or ask the admin: runyard config set memory-per-job <size>, or lower max-concurrent-jobs",
            now - before
        ));
    }
}

/// If runyard-master stopped this job's steps for lack of memory, say so in the job's log, as an
/// error annotation of the job.
fn report_stopped() {
    let Some(unit) = super::share::own_unit() else {
        return;
    };
    let Ok(t) = fs::read_to_string(super::share::stopped_file(&unit)) else {
        return;
    };
    let mut lines = t.lines();
    let pid: Option<u32> = lines.next().and_then(|l| l.trim().parse().ok());
    if pid.is_none() || pid != worker_pid() {
        return;
    }
    let reason: String = lines.collect::<Vec<_>>().join(" ");
    log(&format!("STOPPED: {reason}"));
    println!("::error title=runyard stopped this job::{reason}");
}

pub fn job_completed() -> i32 {
    // SAFETY: single-threaded at this point.
    unsafe { NAME = "job-completed" };
    let p = Paths::get();
    let conf = load_conf(&p);
    let me = identity(&conf);
    report_stopped();
    report_oom(&me.user);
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
    // Free this job's slot (also freed without this when the job's worker exits).
    slot_release(&me.user);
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
        assert_eq!(public_check(Some(private)), Ok(None));
        assert_eq!(public_check(Some(internal)), Ok(None));
        assert!(matches!(public_check(Some("{}")), Ok(Some(_))));
        assert!(matches!(public_check(None), Ok(Some(_))));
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
