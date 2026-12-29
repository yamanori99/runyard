//! `runyard status`: every instance on this host, its service and its recent jobs.

use crate::instance::{self, Instance, Job};
use crate::report::{Event, Report};
use crate::sys::{self, Host};

/// The unit of a runner that has just ended a job and starts again in a few seconds.
const BETWEEN_JOBS: &str = "between jobs";
const REJECTED_BY_GITHUB: &str = "sign-in rejected by GitHub";

pub struct Row {
    pub inst: Instance,
    pub service: String,
    pub state: String,
    pub last: String,
    pub jobs: Vec<Job>,
    /// Why its jobs could not be read from its unit's journal.
    pub unread: Option<String>,
    /// The GitHub job it runs, as runyard-master found it (host/clerk/job_link.rs); only while busy.
    pub job: Option<crate::host::clerk::job_link::JobRef>,
}

/// An instance without registration and service: `remove` without --purge left its user and files.
/// One row per repository: how many runners, how many are up, busy or waiting, and the newest
/// finished job. Removed instances get one row of their own.
fn group_rows(rows: &[Row]) -> Vec<[String; 5]> {
    let mut groups: Vec<(String, Vec<&Row>)> = vec![];
    for r in rows {
        let key = if is_removed(&r.inst) {
            "(removed)".to_string()
        } else {
            r.inst.target_display()
        };
        match groups.iter_mut().find(|g| g.0 == key) {
            Some(g) => g.1.push(r),
            None => groups.push((key, vec![r])),
        }
    }
    groups
        .into_iter()
        .map(|(repo, rs)| {
            let n = rs.len();
            if repo == "(removed)" {
                let names: Vec<&str> = rs.iter().map(|r| r.inst.name.as_str()).collect();
                return [
                    repo,
                    n.to_string(),
                    "removed (user and files kept)".into(),
                    names
                        .iter()
                        .map(|n| {
                            format!(
                                "delete with: {}",
                                crate::host::fix_cmd(&format!("remove {n} --purge"))
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; "),
                    String::new(),
                ];
            }
            let up = |r: &Row| r.service.starts_with("active") || r.service == BETWEEN_JOBS;
            let active = rs.iter().filter(|r| up(r)).count();
            let paused = rs.iter().filter(|r| r.service == PAUSED).count();
            let service = if active == n {
                if n == 1 {
                    "active".to_string()
                } else {
                    format!("active (all {n})")
                }
            } else if active + paused == n {
                format!("{active} active, {paused} {PAUSED}")
            } else {
                let bad: Vec<String> = rs
                    .iter()
                    .filter(|r| !up(r) && r.service != PAUSED)
                    // the repository is in the row; the runner's number tells which one
                    .map(|r| {
                        format!(
                            "#{}: {}",
                            r.inst.name.rsplit('.').next().unwrap_or(""),
                            r.service
                        )
                    })
                    .collect();
                let p = if paused > 0 {
                    format!(", {paused} {PAUSED}")
                } else {
                    String::new()
                };
                format!("{active} of {n} active{p}; {}", bad.join("; "))
            };
            // Anything but a plain idle runner is shown as it is (busy with its job, waiting for a
            // seat, a cut-off job), so the running work is visible without --verbose.
            // (busy runners are counted here; "running jobs" below names their jobs; runners on
            // standby are counted under SERVICE)
            let busy = rs.iter().filter(|r| r.state.starts_with("busy: ")).count();
            let mut parts: Vec<String> = vec![];
            if busy > 0 {
                parts.push(format!("{busy} busy"));
            }
            parts.extend(
                rs.iter()
                    .filter(|r| {
                        !plain_idle(r) && r.state != PAUSED && !r.state.starts_with("busy: ")
                    })
                    .map(|r| r.state.clone()),
            );
            let idle = rs.iter().filter(|r| plain_idle(r)).count();
            if idle > 0 {
                parts.push(format!("{idle} idle"));
            }
            let last = rs
                .iter()
                .flat_map(|r| r.jobs.iter())
                .filter(|j| j.result.is_some())
                .max_by(|a, b| a.finished.cmp(&b.finished))
                .map(|j| {
                    format!(
                        "{}: {} at {}",
                        j.name,
                        j.result.as_deref().unwrap_or("?"),
                        j.finished.as_deref().unwrap_or("?")
                    )
                })
                .unwrap_or_else(|| "none found".into());
            [repo, n.to_string(), service, parts.join(", "), last]
        })
        .collect()
}

/// One entry per runner with a job: who, the job's name and since when, then its address on
/// GitHub (the job's page; the run's, said so, while the job is not confirmed). Idle runners have
/// none.
/// A line of what status shows.
fn fact(rp: &mut Report, text: &str) {
    rp.emit(Event::Fact { text: text.into() });
}

/// A line that is a warning when `problem`.
fn said(rp: &mut Report, problem: bool, text: &str) {
    if problem {
        rp.warn(text);
    } else {
        fact(rp, text);
    }
}

pub fn running_jobs(rows: &[Row]) -> Vec<String> {
    let mut out = vec![];
    for r in rows.iter().filter(|r| r.state.starts_with("busy: ")) {
        let open = r.jobs.last().filter(|j| j.result.is_none());
        let name = r
            .job
            .as_ref()
            .and_then(|j| j.name.clone())
            .or_else(|| open.map(|j| j.name.clone()))
            .unwrap_or_else(|| "?".into());
        let since = open.map_or(String::new(), |j| format!(", since {}", j.started));
        out.push(format!("  {}: {name}{since}", r.inst.display_name()));
        out.push(match &r.job {
            Some(j) => format!("    {}", j.link()),
            None => {
                "    (no address yet: runyard-master looks the job up on GitHub when it starts)"
                    .into()
            }
        });
    }
    out
}

pub const PAUSED: &str = "on standby";

/// Is this service state as it should be: online, between two jobs, or stopped on purpose?
fn well(service: &str) -> bool {
    service.starts_with("active") || [BETWEEN_JOBS, PAUSED, "stopped for update"].contains(&service)
}
/// A runner whose processes are held by the cgroup freezer.
pub const FROZEN: &str = "FROZEN";

/// The runner is on standby (host/seats.rs): its unit is stopped on purpose while as many
/// runners as the job limit are online, and runyard-master starts it when a seat is for it. Not a
/// fault.
pub fn waiting_for_seat(host: &Host, unit: &str, service: &str) -> bool {
    service.starts_with("inactive") && host.p(format!("/run/runyard-seats/wait.{unit}")).exists()
}

fn plain_idle(r: &Row) -> bool {
    r.state == "idle" || r.state.starts_with("idle (no job")
}

pub fn is_removed(inst: &Instance) -> bool {
    inst.unit.is_none() && inst.registration.is_err()
}

fn describe(inst: &Instance, journal_lines: usize) -> Row {
    let (service, jobs, jobs_err) = match &inst.unit {
        None if is_removed(inst) => (
            "removed (user and files kept)".to_string(),
            vec![],
            Some("removed".to_string()),
        ),
        None => (
            "not installed".to_string(),
            vec![],
            Some("no service".to_string()),
        ),
        Some(unit) => {
            let service = match instance::service_state(unit) {
                Ok(s) if s.active != "active" && instance::rejected_by_github(unit) => {
                    format!(
                        "{} ({}): {REJECTED_BY_GITHUB}; runyard sync registers it again (runyard doctor tells more)",
                        s.active, s.sub
                    )
                }
                Ok(s) if s.between_jobs() => BETWEEN_JOBS.to_string(),
                Ok(s) => format!("{} ({})", s.active, s.sub),
                Err(e) => format!("unknown: {e}"),
            };
            match instance::recent_jobs(unit, journal_lines) {
                Ok(j) => (service, j, None),
                Err(e) => (service, vec![], Some(e)),
            }
        }
    };
    let (mut state, last) = summarize(&jobs, jobs_err.as_deref(), journal_lines);
    state = settle_state(state, &service);
    // The journal shows a job without its end when the service was stopped or restarted during
    // it. If the service runs but no job process does, that job is over.
    if state.starts_with("busy: ") && !worker_running(&inst.user()) {
        state = format!(
            "idle (the last job was cut off: {})",
            state.trim_start_matches("busy: ")
        );
    }
    Row {
        inst: inst.clone(),
        service,
        state,
        last,
        jobs,
        unread: jobs_err.filter(|_| inst.unit.is_some()),
        job: None,
    }
}

/// Is a job process (Runner.Worker) of this user running? Unknown counts as yes.
fn worker_running(user: &str) -> bool {
    match std::process::Command::new("pgrep")
        .args(["-u", user, "-f", "Runner.Worker"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(s) => s.code() != Some(1),
        Err(_) => true,
    }
}

/// A job that the log shows as started but never finished is running only while the service is:
/// once the service is down, the job was cut off (GitHub reports it failed or cancelled).
pub fn settle_state(state: String, service: &str) -> String {
    match state.strip_prefix("busy: ") {
        Some(job) if !service.starts_with("active") => {
            let job = job.replacen(" since ", ", started ", 1);
            format!("not running (job cut off when the service stopped: {job})")
        }
        _ => state,
    }
}

/// Current state and last finished job, in words.
pub fn summarize(jobs: &[Job], err: Option<&str>, journal_lines: usize) -> (String, String) {
    if let Some(e) = err {
        return ("unknown".into(), format!("could not read jobs: {e}"));
    }
    let state = match jobs.last() {
        Some(j) if j.result.is_none() => format!("busy: {} since {}", j.name, j.started),
        Some(_) => "idle".into(),
        None => {
            "idle (no job in the last {n} log lines)".replace("{n}", &journal_lines.to_string())
        }
    };
    let last = jobs
        .iter()
        .rev()
        .find(|j| j.result.is_some())
        .map(|j| {
            format!(
                "{}: {} at {}",
                j.name,
                j.result.as_deref().unwrap_or("?"),
                j.finished.as_deref().unwrap_or("?")
            )
        })
        .unwrap_or_else(|| "none found".into());
    (state, last)
}

/// What `status` found on this host: its own display, its JSON and the [`Summary`] for the list
/// of all hosts are made from it.
pub struct Look {
    pub conf: sys::Conf,
    pub rows: Vec<Row>,
    pub maint: Maintenance,
    /// Whether an update waits for a reboot; Err says why that could not be read.
    pub reboot: Result<bool, String>,
}

/// Whether an update waits for a reboot of the host.
pub fn reboot_pending(host: &Host) -> Result<bool, String> {
    let p = host.p("/var/run/reboot-required");
    p.try_exists()
        .map_err(|e| format!("cannot read {}: {e}", p.display()))
}

/// This host in short, as one line of JSON (`status --summary`): what the list of all hosts
/// (`status --all`, status_list.rs) asks each of them for. Made without root.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Summary {
    /// Changes when a field changes meaning or goes; a new field (with a default) leaves it.
    pub schema: u64,
    pub runners: usize,
    /// None: the runners' journal could not be read.
    pub busy: Option<usize>,
    /// The update that runs now.
    pub maintenance: Option<String>,
    /// What should run and does not.
    pub faults: Vec<String>,
    /// What could not be read, so that the host cannot be called well.
    pub undetermined: Vec<String>,
    pub reboot_pending: bool,
    /// OS maintenance is on: it does a pending reboot.
    pub os_update: bool,
    /// When this host's next maintenance starts (unix seconds).
    pub next_window: Option<i64>,
}

impl Summary {
    pub const SCHEMA: u64 = 1;
}

/// A runner's fault in a few words, if it has one. `Err`: it could not be told.
fn fault(host: &Host, r: &Row, maint: &Maintenance) -> Result<Option<String>, String> {
    let name = r.inst.display_name();
    if is_removed(&r.inst) {
        // Without root the registration cannot be read. `remove` deletes the record, so a runner
        // that has one is not removed: its unit is missing.
        let record = instance::record_path(host, &r.inst.name);
        return record
            .try_exists()
            .map(|there| there.then(|| format!("{name} not installed")))
            .map_err(|e| format!("cannot read {}: {e}", record.display()));
    }
    if let Some(e) = r.service.strip_prefix("unknown: ") {
        return Err(format!("{name}: {e}"));
    }
    if r.state.starts_with(FROZEN) {
        // an update that runs holds runners on purpose
        return Ok((!maint.live).then(|| format!("{name} frozen")));
    }
    if well(&r.service) {
        return Ok(None);
    }
    if r.service.contains(REJECTED_BY_GITHUB) {
        return Ok(Some(format!("{name} {REJECTED_BY_GITHUB}")));
    }
    // "failed (failed)": the state without systemd's sub-state
    let service = r.service.split(" (").next().unwrap_or(&r.service);
    Ok(Some(format!("{name} {service}")))
}

pub fn summary(host: &Host, look: &Look, now: i64) -> Summary {
    use crate::host::update::osupdate;
    let mut faults = vec![];
    let mut undetermined = vec![];
    // a state that is there and cannot be read must not pass for none
    for f in ["state", "drained"] {
        let p = host.p(MAINT_DIR).join(f);
        if let Err(e) = std::fs::File::open(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            undetermined.push(format!("cannot read {}: {e}", p.display()));
        }
    }
    if look.maint.leftover() {
        faults.push("an update was interrupted".to_string());
    }
    for r in &look.rows {
        // said once, by the interrupted update
        if r.service == LEFT_STOPPED {
            continue;
        }
        match fault(host, r, &look.maint) {
            Ok(f) => faults.extend(f),
            Err(e) => undetermined.push(e),
        }
    }
    let reboot = match &look.reboot {
        Ok(b) => *b,
        Err(e) => {
            undetermined.push(e.clone());
            false
        }
    };
    let plan = osupdate::plan(&look.conf, &hostname(host));
    if let Err(e) = &plan {
        undetermined.push(format!("invalid setting: {e}"));
    }
    let runners = || look.rows.iter().filter(|r| !is_removed(&r.inst));
    Summary {
        schema: Summary::SCHEMA,
        runners: runners().count(),
        busy: runners()
            .all(|r| r.unread.is_none())
            .then(|| runners().filter(|r| r.state.starts_with("busy: ")).count()),
        maintenance: look.maint.text.clone().filter(|_| look.maint.live),
        faults,
        undetermined,
        reboot_pending: reboot,
        os_update: plan.as_ref().is_ok_and(|p| p.enabled),
        next_window: plan
            .ok()
            .filter(|p| p.enabled)
            .and_then(|p| osupdate::next_start(&p, now)),
    }
}

/// `status --summary`.
pub fn run_summary(host: &Host) -> Result<i32, String> {
    let s = summary(
        host,
        &look(host)?,
        crate::host::update::osupdate::epoch_now(),
    );
    crate::out::data(&serde_json::to_string(&s).map_err(|e| e.to_string())?);
    Ok(0)
}

pub struct Options {
    pub json: bool,
    /// What it shows as events (JSON lines), for the machine that asked over SSH to lay out.
    pub events: bool,
    pub jobs: usize,
    pub verbose: bool,
}

/// Look at every runner of this host and what waits on it.
pub fn look(host: &Host) -> Result<Look, String> {
    let conf = host.conf()?;
    let instances = instance::discover(host)?;
    let mut rows: Vec<Row> = instances.iter().map(|i| describe(i, 2000)).collect();
    // Grouped by repository (several runners serve one repository), removed instances last.
    rows.sort_by_key(|r| {
        (
            is_removed(&r.inst),
            r.inst.target_display(),
            crate::target::member_number(
                r.inst.name.rsplit_once('.').map(|x| x.0).unwrap_or(""),
                &r.inst.name,
            )
            .unwrap_or(0),
            r.inst.name.clone(),
        )
    });
    for r in rows.iter_mut().filter(|r| is_removed(&r.inst)) {
        r.state = format!(
            "delete with: {}",
            crate::host::fix_cmd(&format!("remove {} --purge", r.inst.name))
        );
        r.last = String::new();
    }
    let maint = maintenance(host);
    for r in rows.iter_mut() {
        if let Some(u) = &r.inst.unit
            && let Ok(st) = instance::service_state(u)
            && st.frozen()
        {
            r.service = format!("{} ({}), takes no job", st.active, st.freezer);
            r.state = format!(
                "{FROZEN}: {}",
                crate::host::fix_cmd(&format!("start {}", r.inst.name))
            );
            continue;
        }
        if let Some(u) = &r.inst.unit
            && waiting_for_seat(host, u, &r.service)
        {
            r.service = PAUSED.into();
            r.state = PAUSED.into();
        }
        if let Some(u) = &r.inst.unit
            && maint.drained.iter().any(|d| d == u)
            && !r.service.starts_with("active")
        {
            r.service = if maint.live {
                "stopped for update".into()
            } else {
                LEFT_STOPPED.into()
            };
        }
    }
    let scout = host.p("/run/runyard-scout/out");
    for r in rows.iter_mut().filter(|r| r.state.starts_with("busy: ")) {
        if let Some(u) = &r.inst.unit {
            r.job = crate::host::clerk::job_link::load_in(&scout, u);
        }
    }
    Ok(Look {
        conf,
        rows,
        maint,
        reboot: reboot_pending(host),
    })
}

pub fn run(host: &Host, o: &Options) -> Result<i32, String> {
    if o.events {
        crate::host::read_from_machine();
    }
    let (json, show_jobs, verbose) = (o.json, o.jobs, o.verbose);
    let Look {
        conf,
        rows,
        maint,
        reboot,
    } = look(host)?;
    let space = sys::disk_space(&host.p(conf.runner_root()));
    let mem = std::fs::read_to_string(host.p("/proc/meminfo"))
        .ok()
        .and_then(|t| sys::parse_meminfo(&t));

    if json {
        // `schema` changes when a field changes meaning or goes; a new field leaves it
        let v = serde_json::json!({
            "schema": 1,
            "host": hostname(host),
            "disk_free_bytes": space.map(|s| s.0),
            "disk_total_bytes": space.map(|s| s.1),
            "min_free_gib": conf.min_free_gib(space.map(|s| s.1)),
            "maintenance": maint.text,
            "maintenance_leftover": maint.leftover(),
            // null: could not be read
            "reboot_pending": reboot.as_ref().ok(),
            "seats": crate::seat_limit::doctor(host, &conf).detail,
            "runners": rows.iter().map(|r| serde_json::json!({
                "name": r.inst.name,
                "user": r.inst.user(),
                "url": r.inst.registration.as_ref().ok().map(|x| x.url.clone()),
                "runner_name": r.inst.registration.as_ref().ok().map(|x| x.runner_name.clone()),
                "registration_error": r.inst.registration.as_ref().err(),
                "unit": r.inst.unit,
                "service": r.service,
                "state": r.state,
                "last_job": r.last,
                "job": r.job.as_ref().map(|j| serde_json::json!({
                    "name": j.name,
                    "url": j.url(),
                    "run_url": j.run_url(),
                    "run_id": j.run_id,
                    "run_attempt": j.attempt,
                    "job_id": j.job_id,
                    "confirmed": j.job_id.is_some(),
                })),
            })).collect::<Vec<_>>(),
        });
        crate::out::data(&format!("{v:#}"));
        return Ok(0);
    }

    let mut rp = if o.events {
        Report::json_stdout()
    } else {
        Report::stdout(verbose)
    };
    let rp = &mut rp;
    rp.heading(
        &hostname(host),
        Some(&format!(
            "runyard {}{}",
            env!("RUNYARD_VERSION_LONG"),
            if crate::builds::is_release_build() {
                ""
            } else {
                " (not a release)"
            }
        )),
    );
    if maint.leftover() {
        rp.fail(&format!(
            "INTERRUPTED UPDATE: an update ({}) ended without starting its runners again. {}",
            maint.text.as_deref().unwrap_or("state unknown"),
            recovery_hint()
        ));
    } else if let Some(m) = &maint.text {
        rp.warn(&format!(
            "maintenance: {m} (an update is running; new jobs wait on GitHub; runners come back when it ends)"
        ));
    }
    match space {
        Some((free, total)) => fact(
            rp,
            &format!(
                "disk: {:.1} GiB free of {:.1} GiB under {} (jobs refuse to start below {} GiB{})",
                sys::gib(free),
                sys::gib(total),
                conf.runner_root(),
                conf.min_free_gib(Some(total)),
                if conf.min_free_is_auto() {
                    ": min-free-gib auto, a tenth of the disk"
                } else {
                    ""
                }
            ),
        ),
        None => fact(
            rp,
            &format!(
                "disk: could not determine free space under {}",
                conf.runner_root()
            ),
        ),
    }
    match mem {
        Some((avail, total)) => fact(
            rp,
            &format!(
                "memory: {:.1} GiB available of {:.1} GiB",
                sys::gib(avail),
                sys::gib(total)
            ),
        ),
        None => fact(rp, "memory: could not determine"),
    }
    fact(
        rp,
        &format!(
            "settings: {}",
            match crate::config::changed(&conf) {
                v if v.is_empty() => "all runyard's defaults".to_string(),
                v => format!("differ from the defaults: {}", v.join(", ")),
            }
        ),
    );
    fact(
        rp,
        &format!(
            "seats held: {}",
            crate::seat_limit::doctor(host, &conf).detail
        ),
    );
    let (warn, share) = crate::host::master::share::report(&conf);
    said(rp, warn, &format!("per job: {share}"));
    if crate::host::master::enabled(&conf).is_some() {
        let d = crate::host::master::demand::load(&host.p("/run/runyard-scout/out/demand.json"));
        let (line, problem) = crate::host::master::demand::summary(
            d.as_ref(),
            crate::host::master::demand::now_epoch(),
            crate::host::master::demand::load_started(
                &host.p("/run/runyard-scout/out/scout.started"),
            ),
        );
        said(rp, problem, &format!("seats: {line}"));
        if let Some(u) = crate::host::master::demand::unserved_summary(
            d.as_ref(),
            crate::host::master::demand::now_epoch(),
        ) {
            rp.warn(&format!("repositories without runners: {u}"));
        }
        if let Some(o) = crate::host::master::demand::org_summary(
            d.as_ref(),
            crate::host::master::demand::now_epoch(),
        ) {
            rp.fail(&format!("organization runners: {o}"));
        }
        if let Some(o) = crate::host::master::demand::public_summary(d.as_ref()) {
            rp.fail(&o);
        }
        let stuck = crate::host::master::stuck::read(&host.p("/run/runyard-scout/out/stuck"));
        if let Some(s) = crate::host::master::stuck::summary(&stuck) {
            rp.warn(&s);
        }
        let lost = crate::host::master::not_acquired::read(
            &host.p("/run/runyard-scout/out/not-acquired"),
            crate::host::master::demand::now_epoch(),
        );
        if let Some(s) = crate::host::master::not_acquired::summary(&lost) {
            rp.warn(&s);
        }
        if let Some((e, _)) = crate::host::master::demand::expiry_summary(
            &host.p("/run/runyard-scout/out/token-expiry"),
            crate::host::master::demand::now_epoch(),
        ) {
            rp.warn(&e);
        }
    }
    if let Some(line) = os_update_line(host, &conf, &reboot) {
        fact(rp, &format!("OS maintenance: {line}"));
    }
    if !host.is_fake() {
        let (line, problem) =
            crate::host::update::channel::summary(&crate::host::Paths::get(), &conf);
        said(rp, problem, &format!("channel: {line}"));
    }
    if !host.is_fake() {
        if let Some(line) = crate::host::sync_job::summary() {
            fact(rp, &line);
        }
        let pending = crate::host::sync_job::deregister_pending();
        if !pending.is_empty() {
            rp.warn(&format!(
                "removed here, still registered on GitHub: {} (the next `runyard sync` deletes them; GitHub drops them by itself after 14 days offline)",
                pending
                    .iter()
                    .map(|(i, _, _)| crate::instance::display_of(i))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let p = crate::host::Paths::get();
    let cancelled = if host.is_fake() {
        vec![]
    } else {
        crate::host::master::drain::cancelled(&p)
    };
    if !cancelled.is_empty() {
        let skip = cancelled.len().saturating_sub(3);
        rp.warn(
            "jobs cancelled in the last 24 hours because a runner was stopped as it took them (re-run them on GitHub):",
        );
        for c in cancelled.iter().skip(skip) {
            fact(rp, &format!("  {c}"));
        }
    }
    if rows.is_empty() {
        rp.aside(&format!(
            "no runners under {} (declare repositories in runyard.toml, then runyard sync)",
            conf.runner_root()
        ));
        return Ok(0);
    }
    let mut prev_repo = String::new();
    let table: Vec<Vec<String>> = if !verbose {
        group_rows(&rows).into_iter().map(|r| r.to_vec()).collect()
    } else {
        rows.iter()
            .map(|r| {
                let repo = r.inst.target_display();
                let shown = if repo == prev_repo && !is_removed(&r.inst) {
                    String::new()
                } else {
                    repo.clone()
                };
                prev_repo = repo;
                vec![
                    shown,
                    r.inst.display_name(),
                    r.service.clone(),
                    r.state.clone(),
                    r.last.clone(),
                ]
            })
            .collect()
    };
    rp.emit(Event::Table {
        head: [
            "REPOSITORY",
            if verbose { "RUNNER" } else { "RUNNERS" },
            "SERVICE",
            "STATE",
            "LAST FINISHED JOB",
        ]
        .map(String::from)
        .to_vec(),
        rows: table,
    });
    let running = running_jobs(&rows);
    if !running.is_empty() {
        fact(rp, "");
        fact(rp, "running jobs:");
        for l in running {
            fact(rp, &l);
        }
    }
    if show_jobs > 0 {
        for r in &rows {
            fact(rp, "");
            fact(
                rp,
                &format!("recent jobs of {} (newest last):", r.inst.display_name()),
            );
            if r.jobs.is_empty() {
                fact(rp, "  none found in the runner log");
            }
            let skip = r.jobs.len().saturating_sub(show_jobs);
            for j in r.jobs.iter().skip(skip) {
                fact(
                    rp,
                    &match (&j.result, &j.finished) {
                        (Some(res), Some(f)) => format!(
                            "  {} | started {} | finished {} | {}",
                            j.name, j.started, f, res
                        ),
                        _ => format!(
                            "  {} | started {} | still running (or its end was not logged)",
                            j.name, j.started
                        ),
                    },
                );
            }
        }
    }
    let unhealthy = rows
        .iter()
        .any(|r| !well(&r.service) && !is_removed(&r.inst))
        || maint.leftover();
    Ok(if unhealthy { 1 } else { 0 })
}

/// The drain state written by the drain (host/drain.rs).
pub struct Maintenance {
    /// "draining since ...", "updating since ...".
    pub text: Option<String>,
    /// Runner units stopped by the update.
    pub drained: Vec<String>,
    /// The update that wrote the state is still running. False with state present means that an
    /// update died without bringing its runners back.
    pub live: bool,
}

impl Maintenance {
    pub fn present(&self) -> bool {
        self.text.is_some() || !self.drained.is_empty()
    }
    pub fn leftover(&self) -> bool {
        self.present() && !self.live
    }
}

pub const MAINT_DIR: &str = "/var/lib/runyard/maintenance";
/// Where versions before 2026-12-11 kept the state.
pub const MAINT_LEGACY_DIR: &str = "/run/runyard";

fn lines_of(p: std::path::PathBuf) -> Vec<String> {
    std::fs::read_to_string(p)
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub fn maintenance(host: &Host) -> Maintenance {
    let state = lines_of(host.p(MAINT_DIR).join("state"));
    let legacy = lines_of(host.p(MAINT_LEGACY_DIR).join("maintenance"));
    // "pid N START": START (field 22 of /proc/N/stat) tells a reused PID apart; older versions
    // wrote only N.
    let (pid, start) = state
        .iter()
        .find_map(|l| l.strip_prefix("pid "))
        .map(|r| {
            let mut w = r.split_whitespace();
            (w.next().map(String::from), w.next().map(String::from))
        })
        .unwrap_or((None, None));
    let pid = pid.filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    let live = pid.as_deref().is_some_and(|p| {
        let cmd_ok = std::fs::read(host.p(format!("/proc/{p}/cmdline"))).is_ok_and(|b| {
            let args: Vec<String> = b
                .split(|c| *c == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            crate::host::is_owner_cmdline(&args)
        });
        let start_ok = match &start {
            None => true,
            Some(s) => proc_start(host, p).as_deref() == Some(s.as_str()),
        };
        cmd_ok && start_ok
    });
    let text = state
        .iter()
        .find(|l| !l.starts_with("pid "))
        .or(legacy.first())
        .cloned();
    let mut drained = lines_of(host.p(MAINT_DIR).join("drained"));
    for u in lines_of(host.p(MAINT_LEGACY_DIR).join("drained")) {
        if !drained.contains(&u) {
            drained.push(u);
        }
    }
    Maintenance {
        text,
        drained,
        live,
    }
}

/// Start time of a process (field 22 of /proc/<pid>/stat, after the command name in parentheses).
fn proc_start(host: &Host, pid: &str) -> Option<String> {
    let stat = std::fs::read_to_string(host.p(format!("/proc/{pid}/stat"))).ok()?;
    let rest = &stat[stat.rfind(") ")? + 2..];
    rest.split_whitespace().nth(19).map(String::from)
}

/// After `runyard start` brought every runner back: forget the state of an update that died.
pub fn clear_leftover(host: &Host) {
    for f in [
        host.p(MAINT_DIR).join("frozen"),
        host.p(MAINT_DIR).join("state"),
        host.p(MAINT_DIR).join("drained"),
        host.p(MAINT_LEGACY_DIR).join("maintenance"),
        host.p(MAINT_LEGACY_DIR).join("drained"),
    ] {
        let _ = std::fs::remove_file(f);
    }
}

/// What brings back runners an interrupted update left stopped, as one sentence. Hosts that last
/// ran an update older than 0.3.0 do not have runyard-wreck.timer, so it is named only when
/// it is active.
pub fn recovery_hint() -> String {
    let o = crate::sys::capture("systemctl", &["is-active", "runyard-wreck.timer"]);
    if o.stdout.trim() == "active" {
        format!(
            "runyard-wreck.timer starts them within 2 minutes; to do it now: {}",
            crate::host::fix_cmd("start")
        )
    } else {
        format!(
            "nothing starts them automatically here (runyard-wreck.timer is not active on this host). \
             Repair the host, which starts every enabled runner when it ends ({}), \
             or start them now: {}",
            crate::host::on_machine("init"),
            crate::host::fix_cmd("start")
        )
    }
}

pub const LEFT_STOPPED: &str = "STOPPED by an interrupted update";

pub fn hostname(host: &Host) -> String {
    std::fs::read_to_string(host.p("/etc/hostname"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(unknown)".into())
}

/// Color a table cell by what each of its parts means (crate::ui::Tone). A grouped cell such as
/// "1 active, 2 on standby" is colored part by part.
pub fn paint_cell(st: crate::ui::Style, col: usize, text: &str) -> String {
    let body = text.trim_end();
    let pad = text.get(body.len()..).unwrap_or("");
    let painted: String = segments(col, body)
        .into_iter()
        .map(|(sep, part, tone)| format!("{sep}{}", st.tone(tone, part)))
        .collect();
    format!("{painted}{pad}")
}

/// Split a cell into (separator before, part, tone). A piece that does not start a known part
/// (a job name with a comma) stays with the one before.
pub fn segments(col: usize, text: &str) -> Vec<(&str, &str, crate::ui::Tone)> {
    let mut out: Vec<(&str, &str, crate::ui::Tone)> = vec![];
    let mut start = 0;
    let mut sep_before: &str = "";
    let mut i = 0;
    while i < text.len() {
        let here = text.get(i..).unwrap_or("");
        let sep: Option<&'static str> = if here.starts_with("; ") {
            Some("; ")
        } else if here.starts_with(", ") {
            Some(", ")
        } else {
            None
        };
        if let Some(sep) = sep
            && text
                .get(i + sep.len()..)
                .is_some_and(|rest| starts_part(col, rest))
        {
            if let Some(part) = text.get(start..i) {
                out.push((sep_before, part, tone_of(col, part)));
            }
            sep_before = sep;
            i += sep.len();
            start = i;
            continue;
        }
        i += text
            .get(i..)
            .and_then(|r| r.chars().next())
            .map_or(1, char::len_utf8);
    }
    if let Some(part) = text.get(start..) {
        out.push((sep_before, part, tone_of(col, part)));
    }
    out
}

/// Does `rest` begin a new part of a cell in column `col`?
fn starts_part(col: usize, rest: &str) -> bool {
    let words = rest.split(' ').collect::<Vec<_>>();
    let first = words.first().copied().unwrap_or("");
    let second = words.get(1).copied().unwrap_or("");
    let counted = first.chars().all(|c| c.is_ascii_digit())
        && !first.is_empty()
        && ["active", "idle", "offline,", "of", "on", "busy"].contains(&second);
    match col {
        2 | 3 => {
            counted
                || rest.starts_with(FROZEN)
                || ["busy", "idle", "not running"]
                    .iter()
                    .any(|w| rest.starts_with(w))
                || (col == 2
                    && rest
                        .split(':')
                        .next()
                        .is_some_and(crate::target::valid_instance))
                    && rest.contains(": ")
        }
        _ => false,
    }
}

/// The tone of one part of a cell: the same meaning gets the same color everywhere.
pub fn tone_of(col: usize, part: &str) -> crate::ui::Tone {
    use crate::ui::Tone::*;
    let t = part.trim();
    let paused = t == PAUSED || t.ends_with(&format!(" {PAUSED}"));
    match col {
        2 => {
            if t.contains("takes no job") || t.contains("frozen") || t.starts_with(LEFT_STOPPED) {
                Fault
            } else if paused {
                Plain
            } else if t.starts_with("removed") {
                Quiet
            } else if t.starts_with("stopped for update")
                || (t.contains(" of ") && t.ends_with(" active"))
            {
                Attention
            } else if t.starts_with("active") || t.ends_with(" active") {
                Working
            } else {
                Fault
            }
        }
        3 => {
            if t.starts_with(FROZEN) {
                Fault
            } else if t.starts_with("busy") || t.ends_with(" busy") {
                Working
            } else if t.starts_with("not running") || t.contains("cut off") {
                Attention
            } else if t.starts_with("delete with") {
                Quiet
            } else {
                Plain
            }
        }
        4 if t.contains(": Failed") || t.contains(": Canceled") => Attention,
        4 => Quiet,
        _ => Plain,
    }
}

/// The runners' table, aligned and coloured by what each part of a cell means; at `width` (0: no
/// limit) the last column wraps within what the others leave of it.
pub fn table_lines(
    head: &[String],
    rows: &[Vec<String>],
    st: crate::ui::Style,
    width: usize,
) -> Vec<String> {
    let n = head.len();
    let w: Vec<usize> = (0..n)
        .map(|i| {
            let col = |r: &Vec<String>| r.get(i).map_or(0, |c| c.chars().count());
            let h = head.get(i).map_or(0, |h| h.len());
            rows.iter().map(col).fold(h, usize::max)
        })
        .collect();
    let start: usize = w.iter().take(n.saturating_sub(1)).map(|x| x + 2).sum();
    let room = (width > 0)
        .then(|| width.saturating_sub(start))
        .filter(|r| *r >= 24);
    let mut out = vec![];
    let mut line = |cells: &[String], header: bool| {
        let mut cells = cells.to_vec();
        let mut more: Vec<String> = vec![];
        if let (Some(room), false, Some(last)) = (room, header, cells.last_mut())
            && last.chars().count() > room
        {
            let mut parts = crate::ui::wrap(last, room).into_iter();
            *last = parts.next().unwrap_or_default();
            more = parts.collect();
        }
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            let padded = if i + 1 == n {
                c.clone()
            } else {
                format!("{:<width$}  ", c, width = w.get(i).copied().unwrap_or(0))
            };
            s.push_str(&if header {
                st.bold(&padded)
            } else {
                paint_cell(st, i, &padded)
            });
        }
        out.push(s.trim_end().to_string());
        for m in more {
            let shown = if header { m } else { paint_cell(st, n - 1, &m) };
            out.push(format!("{}{shown}", " ".repeat(start)));
        }
    };
    line(head, true);
    for r in rows {
        line(r, false);
    }
    out
}

/// One line on OS maintenance: the plan and the last result, and a pending reboot.
pub fn os_update_line(
    host: &Host,
    conf: &sys::Conf,
    reboot: &Result<bool, String>,
) -> Option<String> {
    use crate::host::update::osupdate;
    let name = hostname(host);
    let plan = match osupdate::plan(conf, &name) {
        Ok(p) => p,
        Err(e) => return Some(format!("invalid setting: {e}")),
    };
    let mut parts = vec![];
    if plan.enabled {
        let start = plan.start_min + plan.offset_min;
        parts.push(format!(
            "{} in {} UTC, this host from {:02}:{:02}",
            plan.days,
            plan.window,
            (start / 60) % 24,
            start % 60
        ));
    } else {
        parts.push("off (runyard config set os-update on)".into());
    }
    if !host.is_fake() {
        let p = crate::host::Paths::get();
        match osupdate::last(&p) {
            Some((t, r, d)) => parts.push(format!("last {r} at {t}: {d}")),
            None => parts.push("no cycle yet".into()),
        }
    }
    if *reboot == Ok(true) {
        parts.push("a reboot is pending (done in the next window, drained)".into());
    }
    Some(parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u32, state: &str, job: Option<crate::host::clerk::job_link::JobRef>) -> Row {
        let name = format!("example.A.jl.{n}");
        Row {
            inst: Instance {
                name: name.clone(),
                home: std::path::PathBuf::from("/nonexistent"),
                registration: Err("not registered".into()),
                unit: Some(format!("runyard-runner@{name}.service")),
            },
            service: "active (running)".into(),
            state: state.into(),
            last: String::new(),
            jobs: if state.starts_with("busy") {
                vec![Job {
                    name: "test (studies)".into(),
                    started: "2026-12-12 16:21:05Z".into(),
                    result: None,
                    finished: None,
                }]
            } else {
                vec![]
            },
            unread: None,
            job,
        }
    }

    #[test]
    fn a_runner_between_two_jobs_counts_as_active_and_a_failing_one_is_named_by_its_number() {
        let mut rows = vec![
            row(1, "idle", None),
            row(2, "idle", None),
            row(3, "idle", None),
        ];
        rows[1].service = BETWEEN_JOBS.into();
        assert_eq!(group_rows(&rows)[0][2], "active (all 3)");
        rows[2].service = "failed (failed)".into();
        assert_eq!(
            group_rows(&rows)[0][2],
            "2 of 3 active; #3: failed (failed)"
        );
    }

    #[test]
    fn running_jobs_show_the_job_page_or_the_run_page_and_idle_runners_nothing() {
        use crate::host::clerk::job_link::JobRef;
        let j = |id| JobRef {
            repo: "example/A.jl".into(),
            run_id: 123,
            attempt: 1,
            job_id: id,
            name: Some("test (studies) - 1.13 - ubuntu-latest".into()),
        };
        let rows = vec![
            row(
                1,
                "busy: test (studies) since 2026-12-12 16:21:05Z",
                Some(j(Some(456))),
            ),
            row(
                2,
                "busy: test (studies) since 2026-12-12 16:21:05Z",
                Some(j(None)),
            ),
            row(3, "busy: test (studies) since 2026-12-12 16:21:05Z", None),
            row(4, "idle", None),
        ];
        assert_eq!(
            running_jobs(&rows),
            vec![
                "  example/A.jl #1: test (studies) - 1.13 - ubuntu-latest, since 2026-12-12 16:21:05Z",
                "    https://github.com/example/A.jl/actions/runs/123/job/456",
                "  example/A.jl #2: test (studies) - 1.13 - ubuntu-latest, since 2026-12-12 16:21:05Z",
                "    https://github.com/example/A.jl/actions/runs/123 (the run; which of its jobs could not be confirmed)",
                "  example/A.jl #3: test (studies), since 2026-12-12 16:21:05Z",
                "    (no address yet: runyard-master looks the job up on GitHub when it starts)",
            ]
        );
    }

    #[test]
    fn colors_follow_meaning() {
        use crate::ui::Tone::*;
        let tones = |col, t| {
            segments(col, t)
                .into_iter()
                .map(|(_, p, tone)| (p.to_string(), tone))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            tones(2, "1 active, 2 on standby"),
            vec![("1 active".into(), Working), ("2 on standby".into(), Plain)]
        );
        assert_eq!(tones(2, PAUSED), vec![(PAUSED.into(), Plain)]);
        assert_eq!(
            tones(2, "active (all 3)"),
            vec![("active (all 3)".into(), Working)]
        );
        assert_eq!(
            tones(2, "active (frozen), takes no job"),
            vec![("active (frozen), takes no job".into(), Fault)]
        );
        assert_eq!(
            tones(2, "2 of 3 active; o.paper.2: failed (failed)"),
            vec![
                ("2 of 3 active".into(), Attention),
                ("o.paper.2: failed (failed)".into(), Fault)
            ]
        );
        assert_eq!(tones(2, "stopped for update")[0].1, Attention);
        assert_eq!(tones(2, LEFT_STOPPED)[0].1, Fault);
        assert_eq!(
            tones(3, "2 on standby, 1 idle"),
            vec![("2 on standby".into(), Plain), ("1 idle".into(), Plain)]
        );
        assert_eq!(
            tones(3, "busy: test, shard 2 since 10:00, 1 idle"),
            vec![
                ("busy: test, shard 2 since 10:00".into(), Working),
                ("1 idle".into(), Plain)
            ]
        );
        assert_eq!(tones(3, "not running since t")[0].1, Attention);
        assert_eq!(tones(3, "FROZEN: sudo runyard start x")[0].1, Fault);
        assert_eq!(tones(4, "t: Failed at x")[0].1, Attention);
        assert_eq!(tones(4, "t: Succeeded at x")[0].1, Quiet);
        let plain = crate::ui::Style {
            color: false,
            unicode: false,
        };
        assert_eq!(paint_cell(plain, 2, "1 active, 2 x  "), "1 active, 2 x  ");
    }
    use crate::instance::parse_jobs;

    #[test]
    fn summaries() {
        let j = parse_jobs(
            "t1: Running job: a\nt2: Job a completed with result: Succeeded\nt3: Running job: b\n",
        );
        let (state, last) = summarize(&j, None, 100);
        assert_eq!(state, "busy: b since t3");
        assert_eq!(last, "a: Succeeded at t2");
        let (state, last) = summarize(&[], None, 100);
        assert_eq!(state, "idle (no job in the last 100 log lines)");
        assert_eq!(last, "none found");
        assert_eq!(
            settle_state("busy: b since t3".into(), "active (running)"),
            "busy: b since t3"
        );
        assert_eq!(
            settle_state("busy: b since t3".into(), "inactive (dead)"),
            "not running (job cut off when the service stopped: b, started t3)"
        );
        assert_eq!(settle_state("idle".into(), "inactive (dead)"), "idle");
        let (state, _) = summarize(&[], Some("boom"), 100);
        assert_eq!(state, "unknown");
    }
}
