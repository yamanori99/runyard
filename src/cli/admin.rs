//! `add` and `remove` on the runner host (root).

use crate::instance::{self, Instance};
use crate::registration_token::{self, Kind};
use crate::sys::{self, Host};
use crate::target::{self, Target};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const RUNS_ON: &str = r#"["self-hosted","Linux","X64","runyard"]"#;
const SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub struct AddOpts {
    pub target: Target,
    pub instance: Option<String>,
    pub labels: Option<String>,
    pub token_file: Option<PathBuf>,
    pub removal_token_file: Option<PathBuf>,
    pub reregister: bool,
    /// These runners only (#N), as with `reregister` (sync: GitHub no longer has them).
    pub reregister_members: Vec<u32>,
    /// Runners for this repository (instances <base>-1 ... <base>-N). None: the host's limit on
    /// concurrent jobs, so that one busy repository can use every seat.
    pub count: Option<u32>,
    /// Run by `sync`, which sets CI_RUNS_ON itself: no hint about it.
    pub from_sync: bool,
}

/// Lab runners do not serve public repositories (see visibility.rs).
fn refuse_public(target: &Target) -> Result<(), String> {
    use crate::cli::visibility::{Visibility, of_repo};
    let Target::Repo { owner, repo } = target else {
        return Ok(());
    };
    match of_repo(owner, repo) {
        Visibility::Public => Err(format!(
            "{owner}/{repo} is a public repository; lab runners are for private repositories. Anyone can open a pull request from a fork of a public repository, and its jobs would run on this host; GitHub-hosted runners are free for public repositories. Nothing was changed."
        )),
        Visibility::NotPublic => Ok(()),
        // Fail closed: a runner on a public repository can be reached by anyone's fork.
        Visibility::Unknown(why) => Err(format!(
            "could not check whether {owner}/{repo} is public ({why}); not registering. Try again later (GitHub allows 60 such requests an hour per address)"
        )),
    }
}

fn require_admin(host: &Host) -> Result<(), String> {
    if host.is_fake() {
        return Err("add and remove cannot be used with --root".into());
    }
    if !cfg!(target_os = "linux") {
        return Err("this command changes the runner host; run it there, or pass --host <name> from your machine".into());
    }
    if !sys::is_root() {
        return Err("must run as root: sudo runyard ...".into());
    }
    Ok(())
}

fn require_bootstrap(host: &Host) -> Result<(), String> {
    host.conf()?;
    for f in ["job-started.sh", "job-completed.sh"] {
        if !host.p(sys::HOOKS).join(f).is_file() {
            return Err(format!(
                "{}/{f} missing; run the bootstrap first (runyard init --host <host>)",
                sys::HOOKS
            ));
        }
    }
    Ok(())
}

pub fn add(host: &Host, o: &AddOpts) -> Result<i32, String> {
    require_admin(host)?;
    // Runners are named after what they are registered to (0.10): owner.repo.1, owner.repo.2, ...
    let base = target::key_base(&o.target);
    if let Some(i) = &o.instance
        && i != &base
    {
        crate::out::error(&format!(
            "runyard: --instance {i} is ignored: since 0.10 runners are named after their repository ({base}.<n>)"
        ));
    }
    if let Some(l) = &o.labels
        && (l.is_empty()
            || !l
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.,-".contains(c)))
    {
        return Err("--labels must be comma-separated labels of [A-Za-z0-9_.-]".into());
    }
    require_bootstrap(host)?;
    let conf = host.conf()?;
    let count = match o.count {
        Some(n) if (1..=16).contains(&n) => n,
        Some(n) => return Err(format!("--count must be between 1 and 16, not {n}")),
        None => match crate::seat_limit::limit_on(host, &conf) {
            Ok(0) | Err(_) => 2,
            Ok(n) => n.min(16),
        },
    };
    let url = o.target.url();
    refuse_public(&o.target)?;
    let maint = crate::cli::status::maintenance(host);
    if maint.present() && maint.live {
        return Err(format!(
            "an update is running ({}); add the runners when it has ended (runyard sync --host <host> --watch)",
            maint.text.as_deref().unwrap_or("state unknown")
        ));
    }
    crate::host::clock::require_good_clock()?;
    let p = crate::host::Paths::get();
    // remembered before anything is registered: doctor warns if it ever becomes public
    if let target::Target::Repo { owner, repo } = &o.target {
        crate::keep_private::remember(&p.var_lib, &format!("{owner}/{repo}"))?;
    }
    let all = instance::discover(host)?;
    let of_repo = |i: &&Instance| i.registration.as_ref().is_ok_and(|r| r.url == url);
    // The group: <base>-1 ... <base>-N. Others registered to the same repository are left alone.
    let members: Vec<&Instance> = all
        .iter()
        .filter(|i| target::member_number(&base, &i.name).is_some())
        .collect();
    for m in &members {
        if let Ok(r) = &m.registration
            && r.url != url
        {
            return Err(format!(
                "runner {} is registered to {}, not {url}; remove it first: sudo runyard remove {}",
                m.name, r.url, m.name
            ));
        }
    }
    crate::host::say(&format!(
        "runyard: {} runner(s) for {} as #1 ... #{count} (users {} ..., no sudo)",
        count,
        o.target.display(),
        instance::user_of(&format!("{base}.1"))
    ));
    let mut token: Option<String> = None;
    let mut failed = 0;
    let host_labels = crate::host::runner::instances::base_labels(&conf);
    for n in 1..=count {
        let inst = format!("{base}.{n}");
        crate::host::say("");
        crate::host::say(&format!("==> {}", instance::display_of(&inst)));
        let home = host.p(conf.runner_root()).join(&inst);
        let mut existing = instance::load(host, &inst, home.clone());
        // Only the runners that are down (a registration GitHub no longer accepts).
        if (o.reregister || o.reregister_members.contains(&n))
            && existing.registration.is_ok()
            && existing
                .unit
                .as_deref()
                .is_none_or(|u| instance::service_state(u).is_ok_and(|s| s.active != "active"))
        {
            crate::host::say(&format!(
                "runyard: --reregister: removing the local registration of {inst} (user and files are kept)"
            ));
            forget_local_registration(&existing)?;
            existing = instance::load(host, &inst, home.clone());
        }
        // Registered before 0.18, without --disableupdate. Register it again with
        // --disableupdate (same name; GitHub replaces the old registration), only while it is
        // idle: a busy one keeps its job and switches at the next sync.
        if existing.registration.is_ok()
            && crate::host::runner::listener::info(&p, &inst).start
                != crate::host::runner::listener::Start::Direct
        {
            let idle = existing.unit.as_deref().is_none_or(|u| {
                crate::host::master::drain::stop_for_removal(&p, u, &mut crate::host::Stdout)
            });
            if idle {
                crate::host::say(&format!(
                    "runyard: {inst}: registering again so that runyard keeps its version (systemd starts its listener; it no longer updates itself)"
                ));
                forget_local_registration(&existing)?;
                existing = instance::load(host, &inst, home.clone());
            } else {
                crate::host::say(&format!(
                    "runyard: {inst} is running a job; it is registered again for runyard to keep its version at the next sync"
                ));
            }
        }
        // Registered with other labels of the host than it has now (the setting labels changed):
        // registered again with the new ones, only while it is idle (a busy one at the next sync).
        let mut labels_kept: Option<String> = None;
        if existing.registration.is_ok()
            && let Some(was) = crate::instance::host_labels_of(host, &inst)
            && was != host_labels
        {
            let idle = existing.unit.as_deref().is_none_or(|u| {
                crate::host::master::drain::stop_for_removal(&p, u, &mut crate::host::Stdout)
            });
            if idle {
                crate::host::say(&format!(
                    "runyard: {inst}: registering again with the host's labels {host_labels} (it has {was})"
                ));
                forget_local_registration(&existing)?;
                existing = instance::load(host, &inst, home.clone());
            } else {
                crate::host::say(&format!(
                    "runyard: {inst} is running a job; it is registered again with the labels {host_labels} at the next sync"
                ));
                labels_kept = Some(was);
            }
        }
        let r = if existing.registration.is_ok() {
            crate::host::say(&format!("runyard: {inst} is already registered to {url}"));
            ensure_service(&p, &inst)
        } else {
            if token.is_none() {
                // One token for the whole group: a registration token can register several
                // runners within its hour.
                token = Some(registration_token::obtain(
                    &o.target,
                    Kind::Registration,
                    o.token_file.as_deref(),
                )?);
            }
            register(
                &p,
                host,
                &inst,
                &home,
                &url,
                o.labels.as_deref(),
                &base,
                token.as_deref().unwrap_or(""),
            )
        };
        if let Err(e) = r {
            crate::out::error(&format!("runyard: {inst}: {e}"));
            failed += 1;
            continue;
        }
        let loaded = instance::load(host, &inst, home);
        let runner_name = loaded
            .registration
            .as_ref()
            .map(|r| r.runner_name.clone())
            .unwrap_or_else(|_| "?".into());
        // a runner still registered with the old labels keeps them in its record
        let now = labels_kept.unwrap_or_else(|| host_labels.clone());
        instance::write_record(
            host,
            &inst,
            &url,
            &runner_name,
            o.labels.as_deref().unwrap_or(""),
            &now,
        )?;
    }
    drop(token);
    // Scale down: members above the count, removed only while idle (a busy one keeps its job).
    let extra: Vec<&&Instance> = members
        .iter()
        .filter(|m| target::member_number(&base, &m.name).is_some_and(|k| k > count))
        .collect();
    if !extra.is_empty() {
        let removal =
            registration_token::obtain(&o.target, Kind::Removal, o.removal_token_file.as_deref())?;
        for m in extra {
            crate::host::say("");
            crate::host::say(&format!("==> removing {} (above --count {count})", m.name));
            if let Some(u) = &m.unit
                && !crate::host::master::drain::stop_for_removal(&p, u, &mut crate::host::Stdout)
            {
                crate::host::say(&format!(
                    "runyard: {} is running a job; it is kept for now. Run the same command again when it is idle.",
                    m.name
                ));
                failed += 1;
                continue;
            }
            match crate::host::runner::instances::remove_instance(
                &p,
                &m.name,
                true,
                Some(&removal),
                &mut crate::host::Stdout,
            ) {
                Ok(()) => crate::host::say(&format!("runyard: removed {}", m.name)),
                Err(e) => {
                    crate::out::error(&format!("runyard: {}: {e}", m.name));
                    failed += 1;
                }
            }
        }
    } else if let Some(f) = &o.removal_token_file {
        let _ = std::fs::remove_file(f);
    }
    let others: Vec<&str> = all
        .iter()
        .filter(of_repo)
        .filter(|i| target::member_number(&base, &i.name).is_none())
        .map(|i| i.name.as_str())
        .collect();
    crate::host::say("");
    if !others.is_empty() {
        crate::host::say(&format!(
            "runyard: also registered to {}: {} (not part of {base}-<n>; remove with `runyard remove <name> --purge` when idle)",
            o.target.display(),
            others.join(", ")
        ));
    }
    if failed > 0 {
        return Err(format!(
            "{failed} of the runners could not be set up or removed; see above"
        ));
    }
    crate::host::say(&format!(
        "runyard: done. {} has {count} runner(s) here; at most {} job(s) run at once on this host (runyard config get max-concurrent-jobs).",
        o.target.display(),
        crate::seat_limit::limit_on(host, &conf).unwrap_or(2)
    ));
    if let Target::Repo { owner, repo } = &o.target
        && !o.from_sync
    {
        crate::host::say(
            "runyard: to send this repository's jobs here, set its variable CI_RUNS_ON (README, Getting started, step 4):",
        );
        crate::host::say(&format!(
            "  gh variable set CI_RUNS_ON --repo {owner}/{repo} --body '{RUNS_ON}'"
        ));
    }
    Ok(0)
}

/// Make sure a registered instance has its service and that it runs.
fn ensure_service(p: &crate::host::Paths, inst: &str) -> Result<(), String> {
    let unit = crate::host::runner::instances::enable_service(p, inst)?;
    start_unit(&unit)
}

/// Create the user, register the runner (as that user) and start its service.
#[allow(clippy::too_many_arguments)]
fn register(
    p: &crate::host::Paths,
    host: &Host,
    inst: &str,
    home: &Path,
    url: &str,
    labels: Option<&str>,
    base: &str,
    token: &str,
) -> Result<(), String> {
    let _ = host;
    crate::host::runner::instances::add_instance(p, inst)?;
    let _ = base;
    let user = instance::user_of(inst);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // The name GitHub shows: this host and the number (the repository is the page it is on).
    let n = inst.rsplit(['.', '-']).next().unwrap_or("1");
    let runner_name = format!("{}-{n}", crate::host::hostname());
    let all_labels = labels.unwrap_or("").to_string();
    // registered with --disableupdate: systemd starts its listener and runyard keeps its version
    let pick = crate::host::runner::listener::target(p)?;
    let version = pick.version.to_string();
    let st = Command::new("runuser")
        .args(["-u", &user, "--"])
        .arg(&exe)
        .args([
            "host",
            "install-runner",
            "--url",
            url,
            "--labels",
            &all_labels,
            "--name",
            &runner_name,
            "--version",
            &version,
            "--sha256",
            &pick.sha256,
        ])
        .current_dir(home)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .env("LANG", "C.UTF-8")
        .env("RUNNER_REG_TOKEN", token)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("cannot register as {user}: {e}"))?;
    if !st.success() {
        return Err(format!(
            "registering failed ({st}). The token may have expired (1 hour); run the same command again. The user {user} was kept; `sudo runyard remove {inst} --purge` deletes it."
        ));
    }
    crate::host::runner::listener::set_info(
        p,
        inst,
        crate::host::runner::listener::Start::Direct,
        pick.version,
    )?;
    ensure_service(p, inst)
}

/// Stop and uninstall the service and delete the runner's local registration (.runner,
/// .credentials) without contacting GitHub: for a registration GitHub no longer accepts.
fn forget_local_registration(i: &Instance) -> Result<(), String> {
    let dir = i.home.join("actions-runner");
    // Not with svc.sh: it lives in the runner directory, which the instance user (any job) can
    // change, and must not run as root (host/instances.rs).
    if let Some(unit) = &i.unit {
        let _ = sys::capture("systemctl", &["disable", "--now", unit]);
        let _ = std::fs::remove_file(format!("/etc/systemd/system/{unit}"));
        let _ = std::fs::remove_dir_all(format!("/etc/systemd/system/{unit}.d"));
        let _ = std::fs::remove_file(format!("{}/{}.unit", sys::RECORDS, i.name));
        let _ = sys::capture("systemctl", &["daemon-reload"]);
        crate::host::master::seats::forget(&crate::host::master::seats::dir(), unit);
        crate::host::master::seats::forget(&crate::host::master::job_files::dir(), unit);
    }
    let user = i.user();
    let st = Command::new("runuser")
        .args(["-u", &user, "--", "./config.sh", "remove", "--local"])
        .current_dir(&dir)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .env("HOME", &i.home)
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("cannot run config.sh remove --local: {e}"))?;
    if !st.success() {
        return Err(format!("config.sh remove --local failed ({st})"));
    }
    Ok(())
}

/// The registrations removed here but not yet on GitHub (`remove --unregister-later`): one JSON
/// file per instance, readable by everyone (no secret in it), deleted by `host forget-deregistered`
/// once `sync` has deleted the runner on GitHub.
pub fn deregister_dir() -> PathBuf {
    crate::host::Paths::get().var_lib.join("deregister")
}

fn unregister_later(i: &Instance) -> Result<(), String> {
    let Ok(r) = &i.registration else {
        return Ok(());
    };
    // the registration is another runner's too (see holder_of_same_registration): not deleted
    if let Some(root) = i.home.parent()
        && let Some(other) =
            crate::host::runner::instances::holder_of_same_registration(root, &i.name)
    {
        crate::host::say(&format!(
            "runyard: {}: its registration on GitHub is also {}'s; it is left on GitHub",
            i.name,
            crate::instance::display_of(&other)
        ));
        return forget_local_registration(i);
    }
    let dir = deregister_dir();
    crate::host::mkdir_mode(&dir, 0o755)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // the id, not the name, is what sync deletes: after a repository is renamed, its old address
    // leads to the new one, where another runner of this host may have the same name
    let v = serde_json::json!({ "instance": i.name, "url": r.url, "runner_name": r.runner_name, "runner_id": r.id });
    crate::host::write_atomic(
        &dir.join(format!("{}.json", i.name)),
        format!("{v}\n").as_bytes(),
        0o644,
    )
    .map_err(|e| format!("cannot record the registration of {}: {e}", i.name))?;
    forget_local_registration(i)
}

/// Enable and start a runner unit, then make sure it is still running a few seconds later.
/// On failure, show the end of its journal so the reason is visible right away.
pub fn start_unit(unit: &str) -> Result<(), String> {
    let o = sys::capture("systemctl", &["enable", unit]);
    if !o.ok {
        return Err(format!(
            "systemctl enable {unit} failed: {}",
            o.stderr.trim()
        ));
    }
    // A runner left frozen is active to systemd, so a start alone would do nothing.
    if instance::service_state(unit).is_ok_and(|s| s.frozen()) {
        let o = sys::capture("systemctl", &["thaw", unit]);
        if !o.ok {
            return Err(format!(
                "{unit} is frozen and systemctl thaw failed: {}",
                o.stderr.trim()
            ));
        }
        crate::host::say(&format!(
            "runyard: thawed {unit}: it was frozen and could take no job"
        ));
    }
    // --no-block: without a free seat the start is skipped and the runner stays on standby
    // (host/seats.rs)
    let o = sys::capture("systemctl", &["--no-block", "start", unit]);
    if !o.ok {
        return Err(format!(
            "systemctl start {unit} failed: {}",
            o.stderr.trim()
        ));
    }
    // systemd may hold the start in its queue for a while (behind the clock check the runner is
    // ordered after, or other queued jobs): the unit is "inactive (dead)" then, yet starting. Only a
    // unit that is down with no start queued has failed to start.
    let wait = crate::host::secs_or("RUNYARD_START_WAIT", 120.0);
    let begun = std::time::Instant::now();
    let mut said = false;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let s = instance::service_state(unit)
            .map_err(|e| format!("could not determine whether {unit} is running: {e}"))?;
        if s.active == "active" {
            crate::host::say(&format!(
                "runyard: {unit} is enabled and {} ({})",
                s.active, s.sub
            ));
            return Ok(());
        }
        let queued = queued_jobs(unit);
        if s.active == "inactive"
            && queued.iter().all(|j| !j.starts_with(unit))
            && crate::host::master::seats::is_standby(unit)
        {
            crate::host::say(&format!(
                "runyard: {unit} is enabled and on standby, offline until runyard-master gives it a seat (every seat of this host is held by an online runner)"
            ));
            return Ok(());
        }
        let starting = s.active == "activating" || queued.iter().any(|j| j.starts_with(unit));
        let waited = begun.elapsed().as_secs_f64();
        if starting && waited < wait {
            if !said && waited >= 5.0 {
                crate::host::say(&format!(
                    "runyard: {unit} is still queued to start ({}); waiting up to {} s",
                    if queued.is_empty() {
                        format!("{} ({})", s.active, s.sub)
                    } else {
                        format!("systemd jobs: {}", queued.join("; "))
                    },
                    wait as u64
                ));
                said = true;
            }
            continue;
        }
        if !starting && waited < 5.0 {
            continue;
        }
        let log = sys::capture(
            "journalctl",
            &["-u", unit, "-n", "40", "--no-pager", "-o", "cat"],
        );
        crate::out::error(&format!("runyard: last journal lines of {unit}:"));
        crate::out::error(log.stdout.trim_end());
        return Err(if starting {
            format!(
                "{unit} has not started {} s after `systemctl start` (still {} ({}), queued: {}); it starts when systemd gets to it: check with `systemctl list-jobs`",
                wait as u64,
                s.active,
                s.sub,
                if queued.is_empty() {
                    "nothing".to_string()
                } else {
                    queued.join("; ")
                }
            )
        } else {
            format!(
                "{unit} is {} ({}) {} s after starting, with no start queued; see the journal lines above",
                s.active, s.sub, waited as u64
            )
        });
    }
}

/// systemd's queued jobs (`unit type state`), for saying what a start waits behind.
fn queued_jobs(unit: &str) -> Vec<String> {
    let o = sys::capture("systemctl", &["list-jobs", "--no-legend", "--no-pager"]);
    let all: Vec<String> = o
        .stdout
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().skip(1);
            Some(format!("{} {} {}", f.next()?, f.next()?, f.next()?))
        })
        .collect();
    // the unit's own job first, then the few it may wait behind
    let mut v: Vec<String> = all
        .iter()
        .filter(|j| j.starts_with(unit))
        .cloned()
        .collect();
    v.extend(all.iter().filter(|j| !j.starts_with(unit)).take(3).cloned());
    v
}

/// `runyard start [instance...]`: enable and start the named instances (all if none).
pub fn start(host: &Host, names: &[String]) -> Result<i32, String> {
    require_admin(host)?;
    crate::host::clock::require_good_clock()?;
    let chosen: Vec<Instance> = if names.is_empty() {
        instance::discover(host)?
            .into_iter()
            .filter(|i| !crate::cli::status::is_removed(i))
            .collect()
    } else {
        let mut v: Vec<Instance> = vec![];
        for n in names {
            for i in select(host, n)? {
                if !v.iter().any(|x| x.name == i.name) {
                    v.push(i);
                }
            }
        }
        v
    };
    let maint = crate::cli::status::maintenance(host);
    if maint.present() && maint.live {
        return Err(format!(
            "an update is running ({}); it starts the runners again when it ends. \
             Watch it with: runyard sync --host <host> --watch, or stop it with: runyard sync --host <host> --cancel",
            maint.text.as_deref().unwrap_or("state unknown")
        ));
    }
    if maint.leftover() {
        crate::host::say(&format!(
            "runyard: an interrupted update ({}) left runners stopped; starting them",
            maint.text.as_deref().unwrap_or("state unknown")
        ));
    }
    if chosen.is_empty() {
        crate::host::say("runyard: no runners to start");
        return Ok(0);
    }
    let all_chosen = names.is_empty();
    let mut failed = 0;
    for i in &chosen {
        match &i.unit {
            // registered, but its service is not installed (an add that was cut off): install it
            None if i.registration.is_ok() && !host.is_fake() => {
                crate::host::say(&format!(
                    "runyard: {} is registered but has no service; installing it",
                    i.display_name()
                ));
                if let Err(e) = ensure_service(&crate::host::Paths::get(), &i.name) {
                    crate::out::error(&format!("runyard: {}: {e}", i.name));
                    failed += 1;
                }
            }
            None => {
                crate::out::error(&format!(
                    "runyard: {}: no service installed; {}",
                    i.name,
                    no_service_hint(i)
                ));
                failed += 1;
            }
            Some(unit) => {
                if let Err(e) = start_unit(unit) {
                    crate::out::error(&format!("runyard: {}: {e}", i.name));
                    failed += 1;
                }
            }
        }
    }
    if maint.leftover() && all_chosen && failed == 0 {
        crate::cli::status::clear_leftover(host);
        crate::host::say("runyard: cleared the state left by the interrupted update");
    }
    Ok(if failed > 0 { 1 } else { 0 })
}

pub struct RemoveOpts {
    pub instance: String,
    pub purge: bool,
    pub yes: bool,
    pub token_file: Option<PathBuf>,
    /// Keep a runner that is running a job (exit code 3 if any was kept) instead of cancelling it.
    pub idle_only: bool,
    /// Do not contact GitHub: forget the registration here and record it in
    /// /var/lib/runyard/deregister, for `sync` to delete with gh on your machine (when the
    /// removal token has expired while waiting for a job).
    pub unregister_later: bool,
}

/// Exit code of `remove --idle-only` when a busy runner was kept for a later run.
pub const KEPT_BUSY: i32 = 3;

/// What to do about an instance without a service: a registered one gets it from `add` (which
/// installs the service of an instance already registered); one without a registration is what
/// `remove` without --purge leaves behind.
pub fn no_service_hint(i: &Instance) -> String {
    match &i.registration {
        Ok(_) => format!(
            "install it with: sudo runyard start {} (it keeps the registration)",
            i.name
        ),
        Err(_) => format!(
            "not registered: a removed runner whose user and files were kept. Delete them with: sudo runyard remove {} --purge",
            i.name
        ),
    }
}

pub fn confirm(question: &str) -> Result<bool, String> {
    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|e| format!("cannot ask for confirmation (no terminal: {e}); pass --yes"))?;
    write!(tty, "{question} [y/N] ").map_err(|e| e.to_string())?;
    tty.flush().ok();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(tty), &mut line)
        .map_err(|e| e.to_string())?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

/// The instances `what` names: an instance name, or <owner>/<repo> for every runner of it.
pub fn select(host: &Host, what: &str) -> Result<Vec<Instance>, String> {
    let all = instance::discover(host)?;
    // one runner as status shows it: owner/repo#2 (or "owner/repo #2"), organization#2 (or
    // "organization (organization) #2")
    if let Some((repo, n)) = what.split_once('#') {
        let repo = repo.trim().trim_end_matches("(organization)").trim();
        let t = Target::parse(repo, !repo.contains('/'))?;
        let n: u32 = n
            .trim()
            .parse()
            .map_err(|_| format!("'{what}': the number after # is not a number"))?;
        let key = format!("{}.{n}", target::key_base(&t));
        return all
            .into_iter()
            .find(|i| i.name.eq_ignore_ascii_case(&key))
            .map(|i| vec![i])
            .ok_or_else(|| {
                format!("no runner {what} on this host (see runyard status --verbose)")
            });
    }
    if what.contains('/') {
        let url = Target::parse(what, false)?.url();
        let v: Vec<Instance> = all
            .into_iter()
            .filter(|i| {
                i.registration
                    .as_ref()
                    .is_ok_and(|r| r.url.eq_ignore_ascii_case(&url))
            })
            .collect();
        if v.is_empty() {
            return Err(format!(
                "no runner of {what} on this host (see runyard status)"
            ));
        }
        return Ok(v);
    }
    if !target::valid_instance(what) {
        return Err(format!(
            "'{what}' is neither <owner>/<repo> nor a runner's name"
        ));
    }
    all.into_iter()
        .find(|i| i.name == what)
        .map(|i| vec![i])
        .ok_or_else(|| format!("no runner {what} (see runyard status --verbose)"))
}

pub fn remove(host: &Host, o: &RemoveOpts) -> Result<i32, String> {
    require_admin(host)?;
    require_bootstrap(host)?;
    let chosen = select(host, &o.instance)?;
    let what = if o.purge {
        "unregister and delete their users and files"
    } else {
        "unregister and stop their services"
    };
    crate::host::say(&format!(
        "runyard: {} runner(s) of {}: will {what}",
        chosen.len(),
        chosen
            .first()
            .map(Instance::target_display)
            .unwrap_or_default()
    ));
    for i in &chosen {
        if !o.idle_only && sys::capture("pgrep", &["-u", &i.user(), "-f", "Runner.Worker"]).ok {
            crate::host::say(&format!(
                "runyard: WARNING: {} is running a job now; removing it cancels that job (wait for it to finish to avoid that)",
                i.name
            ));
        }
    }
    if !o.yes && !confirm("Continue?")? {
        crate::host::say("runyard: cancelled; nothing changed");
        return Ok(1);
    }
    let mut token: Option<String> = None;
    let p = crate::host::Paths::get();
    let mut failed = 0;
    let mut kept = 0;
    for inst in &chosen {
        if let Some(u) = &inst.unit {
            // Stopped the safe way when idle (no job can slip in); a busy one was confirmed
            // above, or is kept with --idle-only.
            if !crate::host::master::drain::stop_for_removal(&p, u, &mut crate::host::Stdout)
                && o.idle_only
            {
                crate::host::say(&format!(
                    "runyard: {} is running a job; it is kept for now (run the same command again when it is idle)",
                    inst.name
                ));
                kept += 1;
                continue;
            }
        }
        if o.unregister_later {
            match unregister_later(inst).and_then(|()| {
                crate::host::runner::instances::remove_instance(
                    &p,
                    &inst.name,
                    o.purge,
                    None,
                    &mut crate::host::Stdout,
                )
            }) {
                Ok(()) => crate::host::say(&format!(
                    "runyard: removed {} here; its registration on GitHub is deleted by the next sync",
                    inst.name
                )),
                Err(e) => {
                    crate::out::error(&format!("runyard: {}: {e}", inst.name));
                    failed += 1;
                }
            }
            continue;
        }
        if let Ok(r) = &inst.registration
            && token.is_none()
        {
            let target = Target::from_url(&r.url)
                .ok_or_else(|| format!("cannot parse the registered URL {}", r.url))?;
            token = Some(registration_token::obtain(
                &target,
                Kind::Removal,
                o.token_file.as_deref(),
            )?);
        }
        match crate::host::runner::instances::remove_instance(
            &p,
            &inst.name,
            o.purge,
            token.as_deref(),
            &mut crate::host::Stdout,
        ) {
            Ok(()) => crate::host::say(&format!("runyard: removed {}", inst.name)),
            Err(e) => {
                crate::out::error(&format!("runyard: {}: {e}", inst.name));
                failed += 1;
            }
        }
    }
    if failed > 0 {
        return Err(format!(
            "{failed} runner(s) could not be removed; see above"
        ));
    }
    if kept > 0 {
        return Ok(KEPT_BUSY);
    }
    Ok(0)
}
