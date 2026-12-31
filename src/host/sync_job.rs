//! The host side of `sync`: the steps run as the transient unit runyard-sync, so they
//! go on to the end when the SSH session ends. Waiting is done here: a runner that is running a
//! job is removed as soon as the job has ended, and the update (if any) runs last.
//!
//!   host sync-start FILE   (root) take the job and its token files, start the unit, show it
//!   host sync-run FILE     the unit: run the steps
//!   host sync-follow       show the running sync (or the last result); needs no root
//!   host sync-cancel       (root) stop it after the step that is running
//!
//! The job's token files are moved to /run/runyard-sync (root, 0700, tmpfs) and given to the
//! steps as files, never on a command line. A removal token is good for one hour: a runner whose
//! job ends later is removed here without contacting GitHub, and recorded in
//! /var/lib/runyard/deregister for the next sync to delete on GitHub with gh.

use super::{Paths, say};
use crate::report::Event;
use crate::sys;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT: &str = "runyard-sync.service";

/// How long the removal token is used after the job was received (GitHub: one hour).
const TOKEN_FRESH_SECS: i64 = 45 * 60;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case",
    tag = "do",
    deny_unknown_fields
)]
pub enum JobStep {
    Config {
        key: String,
        value: String,
    },
    Add {
        repo: String,
        instance: String,
        count: u32,
        labels: Option<String>,
        token: String,
        removal_token: String,
        /// Members whose registration GitHub no longer has: registered again (each while it is
        /// not running). Sent only to a host that says it can (RUNYARD-REREGISTER).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reregister: Vec<u32>,
    },
    Remove {
        instance: String,
        token: Option<String>,
        /// The repository whose runners an earlier step of this job adds in place of this one:
        /// if that step failed, this runner is kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_add: Option<String>,
    },
    /// The repositories whose jobs warn that their README lacks the keep-private badge.
    Unbadged {
        repos: Vec<String>,
    },
    /// Delete the record of a registration that sync has deleted on GitHub.
    Forget {
        instance: String,
    },
    /// The update (bootstrap) of this host, after every other step.
    Update,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub steps: Vec<JobStep>,
    /// Seconds to wait for a runner's job before its removal is given up (until the next sync).
    pub wait_timeout: u64,
    /// When the host received the job (set by sync-start).
    #[serde(default)]
    pub received: i64,
    /// Write events (JSON lines) for the machine that runs sync, which lays them out. Sent only
    /// to a host that says it can (RUNYARD-EVENTS): one of before refuses the job.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub events: bool,
    /// A build of runyard to install before the steps (set by sync-start from --install): the
    /// steps then run with it. sync-start returns at once, so that your machine can start the
    /// next host's sync, with its sudo password, while this one drains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<JobInstall>,
}

/// What `host install` is given: the build (vX.Y.Z or dev@<commit>), the directory it was
/// delivered to, and whether it may be older than what runs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct JobInstall {
    pub build: String,
    pub from: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_older: bool,
}

impl JobStep {
    pub fn describe(&self) -> String {
        match self {
            JobStep::Config { key, value } => format!("config set {key} {value}"),
            JobStep::Unbadged { repos } if repos.is_empty() => {
                "no job warns of a missing keep-private badge".into()
            }
            JobStep::Unbadged { repos } => format!(
                "jobs of {} warn of a missing keep-private badge",
                repos.join(", ")
            ),
            JobStep::Add {
                repo,
                instance,
                count,
                reregister,
                ..
            } => {
                let _ = instance;
                if reregister.is_empty() {
                    format!("add {repo}: {count} runner(s) #1..{count}")
                } else {
                    format!(
                        "add {repo}: {count} runner(s) #1..{count}, registering {} again",
                        reregister
                            .iter()
                            .map(|n| format!("#{n}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            }
            JobStep::Remove { instance, .. } => {
                format!("remove {}", crate::instance::display_of(instance))
            }
            JobStep::Forget { instance } => {
                format!(
                    "forget {} (deleted on GitHub by sync)",
                    crate::instance::display_of(instance)
                )
            }
            JobStep::Update => "update this host".into(),
        }
    }

    /// Checked again on the host: nothing in a job may reach a command line unchecked.
    fn check(&self) -> Result<(), String> {
        let inst_ok = |i: &str| {
            crate::target::valid_instance(i)
                .then_some(())
                .ok_or(format!("invalid runner name '{i}'"))
        };
        match self {
            JobStep::Config { key, value } => {
                crate::config::check(crate::config::key(key)?, value).map(|_| ())
            }
            JobStep::Unbadged { repos } => {
                repos
                    .iter()
                    .try_for_each(|r| match crate::target::Target::parse(r, false)? {
                        crate::target::Target::Repo { .. } => Ok(()),
                        crate::target::Target::Org { .. } => {
                            Err(format!("invalid repository '{r}'"))
                        }
                    })
            }
            JobStep::Add {
                repo,
                instance,
                count,
                labels,
                reregister,
                ..
            } => {
                let t = crate::target::Target::parse(repo, !repo.contains('/'))?;
                if let Some(n) = reregister.iter().find(|n| !(1..=*count).contains(*n)) {
                    return Err(format!("invalid runner #{n} to register again"));
                }
                // the base of the runner keys
                if instance != &crate::target::key_base(&t) {
                    return Err(format!("invalid runner name '{instance}'"));
                }
                if !(1..=16).contains(count) {
                    return Err(format!("invalid count {count}"));
                }
                if let Some(l) = labels
                    && !l
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_.,-".contains(c))
                {
                    return Err(format!("invalid labels '{l}'"));
                }
                Ok(())
            }
            JobStep::Remove {
                instance,
                after_add,
                ..
            } => {
                if let Some(r) = after_add {
                    crate::target::Target::parse(r, !r.contains('/'))?;
                }
                inst_ok(instance)
            }
            JobStep::Forget { instance } => inst_ok(instance),
            JobStep::Update => Ok(()),
        }
    }

    fn token_paths(&mut self) -> Vec<&mut String> {
        match self {
            JobStep::Add {
                token,
                removal_token,
                ..
            } => vec![token, removal_token],
            JobStep::Remove { token: Some(t), .. } => vec![t],
            _ => vec![],
        }
    }
}

pub struct SyncPaths {
    /// result and state (readable by everyone)
    pub dir: PathBuf,
    /// the job and its tokens (root only, tmpfs)
    pub run: PathBuf,
    pub out: PathBuf,
}

pub fn paths() -> SyncPaths {
    let p = Paths::get();
    SyncPaths {
        dir: super::test_env("RUNYARD_SYNC_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| p.var_lib.join("sync")),
        run: PathBuf::from(
            super::test_env("RUNYARD_SYNC_RUN").unwrap_or_else(|| "/run/runyard-sync".into()),
        ),
        out: p.log_dir.join("sync.out"),
    }
}

fn set_state(sp: &SyncPaths, text: &str) {
    let _ = super::write_atomic(&sp.dir.join("state"), format!("{text}\n").as_bytes(), 0o644);
}

fn running() -> bool {
    crate::host::update::run_update::unit_running(UNIT)
}

/// One line about the sync of this host for `status`: what runs now, or how the last one ended.
pub fn summary() -> Option<String> {
    let sp = paths();
    if running() {
        let st = fs::read_to_string(sp.dir.join("state")).unwrap_or_default();
        return Some(format!("sync running: {}", st.trim()));
    }
    let r = fs::read_to_string(sp.dir.join("result")).ok()?;
    let mut w = r.splitn(3, ' ');
    let rc: i32 = w.next()?.trim().parse().ok()?;
    let when = super::format_time(w.next()?.trim().parse().ok()?, "%Y-%m-%d %H:%M UTC");
    let text = w.next().unwrap_or("").trim();
    Some(match rc {
        0 => format!("last sync: done at {when}"),
        _ => format!(
            "last sync: ended at {when}: {text} (output: {})",
            sp.out.display()
        ),
    })
}

/// Registrations removed here that sync still has to delete on GitHub: (instance, url, name).
pub fn deregister_pending() -> Vec<(String, String, String)> {
    let dir = crate::cli::admin::deregister_dir();
    let mut v = vec![];
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let Ok(t) = crate::instance::read_untrusted(&e.path(), 4096) else {
                continue;
            };
            if let Ok(j) = serde_json::from_str::<serde_json::Value>(&t) {
                let g = |k: &str| j.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                v.push((g("instance"), g("url"), g("runner_name")));
            }
        }
    }
    v.sort();
    v
}

/// `host sync-start FILE`.
pub fn start(file: &Path, follow: bool, install: Option<JobInstall>) -> i32 {
    if !sys::is_root() && !super::testing() {
        crate::out::error("runyard: host sync-start must run as root");
        return 1;
    }
    let host = super::hostname();
    let sp = paths();
    if running() {
        // the uploaded files are deleted unread
        let _ = fs::remove_file(file);
        say(&format!(
            "a sync is already running on {host}; it was not started again. Watch it: runyard sync --host {host} --watch"
        ));
        return 1;
    }
    let mut job: Job = match crate::registration_token::read_private_file(file, "job file")
        .and_then(|t| serde_json::from_str(&t).map_err(|e| format!("job file: {e}")))
    {
        Ok(j) => j,
        Err(e) => {
            crate::out::error(&format!("runyard: {e}"));
            return 1;
        }
    };
    for d in [
        &sp.dir,
        &sp.out.parent().unwrap_or(Path::new("/")).to_path_buf(),
    ] {
        let _ = super::mkdir_mode(d, 0o755);
    }
    // tokens of an earlier job are not used again
    let _ = fs::remove_dir_all(&sp.run);
    if let Err(e) = super::mkdir_mode(&sp.run, 0o700) {
        crate::out::error(&format!("runyard: cannot create {}: {e}", sp.run.display()));
        return 1;
    }
    let mut problem = None;
    if let Some(i) = &install {
        let ok = crate::builds::Build::parse(&i.build).is_some()
            && i.from.starts_with('/')
            && !i.from.contains('$')
            && !i.from.contains("..");
        if !ok {
            problem = Some(format!(
                "--install {} --from {}: not a build and an absolute directory",
                i.build, i.from
            ));
        }
        job.install = install;
    }
    let mut n = 0;
    for s in job.steps.iter_mut() {
        if let Err(e) = s.check() {
            problem.get_or_insert(e);
        }
        for t in s.token_paths() {
            let res = if t.starts_with("/dev/shm/runyard-token.") {
                crate::registration_token::read_token_file(Path::new(t.as_str()))
            } else {
                Err(format!("unexpected token file {t}"))
            };
            match res {
                Ok(tok) => {
                    n += 1;
                    let dest = sp.run.join(format!("token-{n}"));
                    if let Err(e) = super::write_atomic(&dest, format!("{tok}\n").as_bytes(), 0o600)
                    {
                        problem.get_or_insert(format!("cannot keep a token: {e}"));
                    }
                    *t = dest.display().to_string();
                }
                Err(e) => {
                    problem.get_or_insert(e);
                }
            }
        }
    }
    if let Some(e) = problem {
        let _ = fs::remove_dir_all(&sp.run);
        crate::out::error(&format!(
            "runyard: the job was refused, nothing was changed: {e}"
        ));
        return 1;
    }
    job.received = super::unix_now();
    let job_path = sp.run.join("job.json");
    let text = serde_json::to_string_pretty(&job).unwrap_or_default();
    if super::write_atomic(&job_path, text.as_bytes(), 0o600).is_err() {
        crate::out::error(&format!("runyard: cannot write {}", job_path.display()));
        return 1;
    }
    let _ = fs::write(&sp.out, b"");
    let _ = fs::remove_file(sp.dir.join("result"));
    set_state(&sp, "starting");
    let _ = sys::capture("systemctl", &["reset-failed", UNIT]);
    let exe = std::env::current_exe()
        .map(|e| e.display().to_string())
        .unwrap_or_else(|_| "/usr/local/bin/runyard".into());
    let out = sp.out.display().to_string();
    let jp = job_path.display().to_string();
    for a in [&exe, &out, &jp] {
        if a.contains('$') {
            crate::out::error(&format!(
                "runyard: refusing a path that contains a dollar sign: {a}"
            ));
            return 1;
        }
    }
    let ok = Command::new("systemd-run")
        .args([
            "--quiet",
            "--unit=runyard-sync",
            "--slice=runyard-system.slice",
            "--description=runyard sync (host sync-run)",
            "-p",
            "KillMode=mixed",
            // a step that is running (a registration) is allowed to finish
            "-p",
            "TimeoutStopSec=600",
            "--setenv=HOME=/root",
            "--setenv=LANG=C.UTF-8",
        ])
        .arg(&exe)
        .args(["host", "run-logged", &out, &exe, "host", "sync-run", &jp])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        let _ = fs::remove_dir_all(&sp.run);
        crate::out::error(&format!(
            "runyard: could not start {UNIT} with systemd-run; nothing was changed"
        ));
        return 1;
    }
    // an empty job (after an install) says nothing: the sync's last line says how it ended;
    // for a machine that lays out events, the view of the sync says it
    if !job.steps.is_empty() && !job.events {
        say(&format!(
            "sync started on {host} ({} {}); it goes on if this connection ends.",
            job.steps.len(),
            if job.steps.len() == 1 {
                "step"
            } else {
                "steps"
            }
        ));
    }
    if follow { follow_here(&host, false) } else { 0 }
}

/// `events`: the sync's events as they are; else laid out for a person here.
fn follow_here(host: &str, events: bool) -> i32 {
    let sp = paths();
    let closed = format!(
        "view closed; the sync continues on {host}. Watch: runyard sync --host {host} --watch   Result: runyard status --host {host}"
    );
    let res = if events {
        crate::host::update::run_update::follow_unit_events(UNIT, &sp.out, 0, &closed)
    } else {
        let mut rp = crate::report::Report::stdout(false);
        let mut relay = crate::report::Relay::default();
        let r = crate::host::update::run_update::follow_unit_with(UNIT, &sp.out, 0, &mut |b| {
            relay.feed(&mut rp, b)
        });
        relay.end(&mut rp);
        if r.is_err() {
            say("");
            say(&closed);
        }
        r
    };
    match res {
        Ok(()) => last_rc(&sp),
        Err(c) => c,
    }
}

fn last_rc(sp: &SyncPaths) -> i32 {
    fs::read_to_string(sp.dir.join("result"))
        .ok()
        .and_then(|r| r.split_whitespace().next().and_then(|x| x.parse().ok()))
        .unwrap_or(1)
}

/// `host sync-follow`.
pub fn follow(events: bool) -> i32 {
    let host = super::hostname();
    // a sync that installs runyard first says the install itself
    if running() {
        return follow_here(&host, events);
    }
    // runyard is installed before the sync's job starts: that comes first
    if let Some(c) = crate::host::update::channel::follow_running()
        && (c != 0 || !running())
    {
        return c;
    }
    if running() {
        return follow_here(&host, events);
    }
    // ended before this look (a short one): what it did, then how it ended
    let sp = paths();
    if let Ok(out) = fs::read(&sp.out)
        && !out.trim_ascii().is_empty()
    {
        if events {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &out);
        } else {
            let mut rp = crate::report::Report::stdout(false);
            let mut relay = crate::report::Relay::default();
            relay.feed(&mut rp, &out);
            relay.end(&mut rp);
        }
    }
    match summary() {
        Some(s) => say(&format!("{host}: {s}")),
        None => say(&format!("{host}: no sync has run here")),
    }
    0
}

/// `host sync-cancel`.
pub fn cancel() -> i32 {
    if !sys::is_root() && !super::testing() {
        crate::out::error("runyard: host sync-cancel must run as root");
        return 1;
    }
    // runyard is installed before the sync's job starts: stop that too
    use crate::host::update::run_update;
    let mut stopped = false;
    if run_update::unit_running("runyard-install.service") {
        say("stopping the install of runyard ...");
        let _ = sys::capture("systemctl", &["stop", "runyard-install.service"]);
        stopped = true;
    }
    if run_update::unit_running("runyard-update.service") {
        run_update::main(run_update::Opts {
            follow: false,
            cancel: true,
            detach: false,
            supervise: None,
            color: false,
            utf8: false,
            args: vec![],
        });
        stopped = true;
    }
    if !running() {
        if !stopped {
            say("no sync is running; nothing to cancel");
        }
        return 0;
    }
    say("stopping the sync after the step that is running (a registration is not cut off) ...");
    let _ = sys::capture("systemctl", &["stop", UNIT]);
    say(summary().as_deref().unwrap_or("stopped"));
    0
}

/// The program the steps run: this one (tests: a stand-in).
fn step_cmd(args: &[&str]) -> Command {
    match super::test_env("RUNYARD_SYNC_PROGRAM") {
        Some(p) => {
            let mut c = Command::new(p);
            c.args(args);
            c
        }
        None => {
            let exe = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/runyard".into());
            let mut c = Command::new(exe);
            c.args(args);
            c
        }
    }
}

/// Run a step's command to its end, also after a signal (a registration is not cut off);
/// its output goes to ours (writing events: each of its lines as the step's output). The exit
/// code, or None if it could not run.
fn run_step(args: &[&str]) -> Option<i32> {
    let mut cmd = step_cmd(args);
    if super::writes_events() {
        let (reader, writer) = std::io::pipe().ok()?;
        cmd.stdout(writer.try_clone().ok()?).stderr(writer);
        let mut child = cmd.spawn().ok()?;
        // the pipe ends when the program (and what it left running) has closed it
        drop(cmd);
        for line in std::io::BufRead::lines(std::io::BufReader::new(reader)).map_while(Result::ok) {
            match serde_json::from_str::<Event>(&line) {
                Ok(e) => super::tell(e),
                Err(_) => say(&line),
            }
        }
        return wait_through_signals(&mut child);
    }
    let mut child = cmd.spawn().ok()?;
    wait_through_signals(&mut child)
}

fn wait_through_signals(child: &mut std::process::Child) -> Option<i32> {
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st.code().unwrap_or(1)),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
            Err(_) => return None,
        }
    }
}

fn instance_exists(p: &Paths, inst: &str) -> bool {
    p.records.join(format!("{inst}.json")).exists()
        || crate::host::runner::instances::runner_root(p).is_ok_and(|r| r.join(inst).exists())
}

/// `host sync-run FILE`: the unit.
pub fn run(file: &Path) -> i32 {
    super::guard_signals();
    let p = Paths::get();
    let sp = paths();
    let mut job: Job = match fs::read_to_string(file)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(j) => j,
        Err(e) => {
            say(&format!("cannot read the job {}: {e}", file.display()));
            finish(&sp, 1, "the job could not be read");
            return 1;
        }
    };
    if job.events {
        super::write_events();
    }
    if let Some(i) = job.install.take() {
        return install_then_run(&p, &sp, file, job, &i);
    }
    let events = job.events;
    let started = format!(
        "runyard sync on {} at {}: {}",
        super::hostname(),
        super::now_utc("%Y-%m-%d %H:%M:%S UTC"),
        crate::report::count(job.steps.len(), "step", "steps")
    );
    if events {
        super::tell(Event::Detail { text: started });
    } else {
        say(&started);
    }
    let total = job.steps.len();
    let mut failed: Vec<String> = vec![];
    // repositories whose runners could not be added: their old runners are kept
    let mut not_added: BTreeSet<String> = BTreeSet::new();
    let mut cancelled = false;
    for (i, step) in job.steps.iter().enumerate() {
        if super::interrupted().is_some() {
            cancelled = true;
            break;
        }
        let what = step.describe();
        if events {
            super::tell(Event::Step {
                text: format!("[{}/{total}] {what}", i + 1),
            });
        } else {
            say("");
            say(&format!("==> [{}/{total}] {what}", i + 1));
        }
        set_state(&sp, &format!("step {}/{total}: {what}", i + 1));
        let ok = match step {
            JobStep::Config { key, value } => run_step(&["config", "set", key, value]) == Some(0),
            JobStep::Unbadged { repos } => {
                run_step(&["host", "unbadged", "--set", &repos.join(",")]) == Some(0)
            }
            JobStep::Add {
                repo,
                instance,
                count,
                labels,
                token,
                removal_token,
                reregister,
            } => {
                let c = count.to_string();
                let again: Vec<String> = reregister.iter().map(u32::to_string).collect();
                let mut a = vec![
                    "add",
                    repo,
                    "--instance",
                    instance,
                    "--count",
                    &c,
                    "--token-file",
                    token,
                    "--removal-token-file",
                    removal_token,
                    "--from-sync",
                ];
                if let Some(l) = labels {
                    a.extend(["--labels", l]);
                }
                for n in &again {
                    a.extend(["--reregister-member", n]);
                }
                if !repo.contains('/') {
                    a.push("--org");
                }
                let ok = run_step(&a) == Some(0);
                if !ok {
                    not_added.insert(repo.to_ascii_lowercase());
                }
                ok
            }
            JobStep::Remove {
                after_add: Some(r),
                instance,
                ..
            } if not_added.contains(&r.to_ascii_lowercase()) => {
                say(&format!(
                    "{} is kept: the runners that replace it ({r}) could not be added (see above); the next sync removes it once they run",
                    crate::instance::display_of(instance)
                ));
                false
            }
            JobStep::Remove {
                instance, token, ..
            } => match remove(&p, &sp, &job, instance, token.as_deref(), i + 1, total) {
                Ok(()) => true,
                Err(e) => {
                    say(&e);
                    cancelled |= super::interrupted().is_some();
                    false
                }
            },
            JobStep::Forget { instance } => {
                let f = crate::cli::admin::deregister_dir().join(format!("{instance}.json"));
                let _ = fs::remove_file(&f);
                say(&format!("forgot {}", crate::instance::display_of(instance)));
                true
            }
            JobStep::Update => {
                let st = match super::test_env("RUNYARD_UPDATE_BOOTSTRAP") {
                    Some(b) => Command::new(b).status().ok(),
                    None => std::env::current_exe()
                        .ok()
                        .and_then(|e| Command::new(e).args(["host", "bootstrap"]).status().ok()),
                };
                st.is_some_and(|s| s.success())
            }
        };
        if events {
            super::tell(if ok {
                Event::Ok { text: what.clone() }
            } else {
                Event::Fail { text: what.clone() }
            });
        }
        if !ok {
            failed.push(what);
        }
    }
    // tokens that were not used are not kept
    let _ = fs::remove_dir_all(&sp.run);
    say("");
    let (rc, text) = if cancelled {
        (130, "cancelled".to_string())
    } else if failed.is_empty() {
        (0, "done".to_string())
    } else {
        (
            1,
            format!("{} step(s) failed: {}", failed.len(), failed.join("; ")),
        )
    };
    if events {
        // how each step ended is said; the machine that runs sync says how the sync did
        super::tell(match rc {
            130 => Event::Warn {
                text: "sync cancelled".into(),
            },
            _ => Event::Detail {
                text: format!("sync {text}"),
            },
        });
    } else {
        say(&format!("sync {text}"));
    }
    finish(&sp, rc, &text);
    rc
}

/// The job's install first, as `host install --detach` does it (the update drains the host and
/// switches; its lines are the step's output), then the steps, by the program now installed.
fn install_then_run(p: &Paths, sp: &SyncPaths, file: &Path, job: Job, i: &JobInstall) -> i32 {
    let what = format!("install runyard {}", i.build);
    if job.events {
        super::tell(Event::Step { text: what.clone() });
    } else {
        say(&format!("==> {what}"));
    }
    set_state(sp, &what);
    let mut a = vec!["host", "install", &i.build, "--from", &i.from, "--detach"];
    if job.events {
        a.push("--events");
    }
    if i.allow_older {
        a.push("--allow-older");
    }
    let ok = run_step(&a) == Some(0);
    if job.events {
        super::tell(if ok {
            Event::Ok { text: what.clone() }
        } else {
            Event::Fail { text: what.clone() }
        });
    }
    if !ok {
        let text = "runyard was not installed; nothing else was changed";
        if job.events {
            super::tell(Event::Detail {
                text: format!("sync {text}"),
            });
        } else {
            say(&format!("sync {text}"));
        }
        let _ = fs::remove_dir_all(&sp.run);
        finish(sp, 1, text);
        return 1;
    }
    if job.steps.is_empty() {
        let _ = fs::remove_dir_all(&sp.run);
        finish(sp, 0, "done");
        return 0;
    }
    // the rest of the job, without the install, by the program installed now
    let text = serde_json::to_string_pretty(&job).unwrap_or_default();
    if super::write_atomic(file, text.as_bytes(), 0o600).is_err() {
        let text =
            "runyard was installed, but the rest of the job could not be kept; run sync again";
        say(text);
        let _ = fs::remove_dir_all(&sp.run);
        finish(sp, 1, text);
        return 1;
    }
    let mut c = match super::test_env("RUNYARD_SYNC_PROGRAM") {
        Some(t) => Command::new(t),
        None => Command::new(&p.usr_bin),
    };
    c.args(["host", "sync-run"]).arg(file);
    let e = std::os::unix::process::CommandExt::exec(&mut c);
    let text = format!(
        "runyard was installed, but {} could not be run for the rest of the job ({e}); run sync again",
        p.usr_bin.display()
    );
    say(&text);
    let _ = fs::remove_dir_all(&sp.run);
    finish(sp, 1, &text);
    1
}

fn finish(sp: &SyncPaths, rc: i32, text: &str) {
    let line = format!("{rc} {} {}\n", super::unix_now(), text.replace('\n', " "));
    let _ = super::mkdir_mode(&sp.dir, 0o755);
    let _ = super::write_atomic(&sp.dir.join("result"), line.as_bytes(), 0o644);
    set_state(sp, &format!("ended: {text}"));
}

/// Remove one runner: as soon as it is idle (it is never cut off), with the removal token while
/// it is fresh, else here only (recorded for sync to delete on GitHub).
fn remove(
    p: &Paths,
    sp: &SyncPaths,
    job: &Job,
    inst: &str,
    token: Option<&str>,
    n: usize,
    total: usize,
) -> Result<(), String> {
    let start = super::uptime();
    let poll = super::secs_or("RUNYARD_SYNC_POLL", 15.0);
    let mut said = false;
    loop {
        if !instance_exists(p, inst) {
            say(&format!(
                "{inst} is not on this host (any more); nothing to do"
            ));
            return Ok(());
        }
        let age = super::unix_now() - job.received;
        let limit = super::secs_or("RUNYARD_SYNC_TOKEN_FRESH", TOKEN_FRESH_SECS as f64) as i64;
        let fresh = token.filter(|t| age < limit && Path::new(t).exists());
        let mut a = vec!["remove", inst, "--purge", "--yes", "--idle-only"];
        match fresh {
            Some(t) => a.extend(["--token-file", t]),
            None => a.push("--unregister-later"),
        }
        match run_step(&a) {
            Some(0) => return Ok(()),
            Some(crate::cli::admin::KEPT_BUSY) => {
                if !said {
                    let text = format!(
                        "{inst} is running a job; it is removed when the job has ended (waiting at most {} min)",
                        job.wait_timeout / 60
                    );
                    // said at once, while the step waits
                    if job.events {
                        super::tell(Event::Aside { text });
                    } else {
                        say(&text);
                    }
                    said = true;
                }
                set_state(
                    sp,
                    &format!(
                        "step {n}/{total}: waiting for {inst} to finish its job ({} min so far)",
                        ((super::uptime() - start) / 60.0) as u64
                    ),
                );
            }
            Some(_) if fresh.is_some() => {
                say(
                    "removal with the token failed; removing it here and leaving its registration on GitHub to the next sync",
                );
                if run_step(&[
                    "remove",
                    inst,
                    "--purge",
                    "--yes",
                    "--idle-only",
                    "--unregister-later",
                ]) == Some(0)
                {
                    return Ok(());
                }
                return Err(format!("could not remove {inst}"));
            }
            _ => return Err(format!("could not remove {inst}")),
        }
        if super::uptime() - start > job.wait_timeout as f64 {
            return Err(format!(
                "{inst} was still running a job after {} min; it is kept (the next sync removes it)",
                job.wait_timeout / 60
            ));
        }
        if !super::nap(poll) {
            return Err(format!("cancelled while waiting for {inst}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// sync-start checks every step before the install that the same job may carry, so sync does
    /// not send a host a setting that its runyard does not know (`plan_host`).
    #[test]
    fn a_setting_this_program_does_not_know_is_refused_before_anything_runs() {
        let s: JobStep =
            serde_json::from_str(r#"{"do":"config","key":"of-a-later-version","value":"1"}"#)
                .unwrap();
        let e = s.check().unwrap_err();
        assert!(e.contains("unknown setting 'of-a-later-version'"), "{e}");
    }

    #[test]
    fn job_round_trip_and_checks() {
        let j = r#"{"steps":[{"do":"config","key":"max-concurrent-jobs","value":"3"},
            {"do":"add","repo":"o/r","instance":"o.r","count":2,"labels":null,"token":"/dev/shm/runyard-token.A","removal-token":"/dev/shm/runyard-token.B"},
            {"do":"remove","instance":"o.r.3","token":null},{"do":"remove","instance":"o.r.4","token":null,"after-add":"o/r"},{"do":"forget","instance":"o.x.1"},{"do":"update"}],
            "wait_timeout":3600}"#;
        let job: Job = serde_json::from_str(j).unwrap();
        assert_eq!(job.steps.len(), 6);
        // a removal without after-add is written as before (an older host reads it)
        let plain = serde_json::to_string(&job.steps[2]).unwrap();
        assert!(!plain.contains("after"), "{plain}");
        for s in &job.steps {
            s.check().unwrap();
        }
        let bad = [
            JobStep::Config {
                key: "nope".into(),
                value: "1".into(),
            },
            JobStep::Remove {
                instance: "../etc".into(),
                token: None,
                after_add: None,
            },
            JobStep::Add {
                repo: "o/r".into(),
                instance: "r".into(),
                count: 2,
                labels: Some("a b".into()),
                token: String::new(),
                removal_token: String::new(),
                reregister: vec![],
            },
            JobStep::Add {
                repo: "o/r".into(),
                instance: "r".into(),
                count: 2,
                labels: None,
                token: String::new(),
                removal_token: String::new(),
                reregister: vec![3],
            },
        ];
        for b in bad {
            assert!(b.check().is_err(), "{b:?}");
        }
        assert!(
            serde_json::from_str::<Job>(r#"{"steps":[{"do":"rm -rf"}],"wait_timeout":1}"#).is_err()
        );
    }
}
