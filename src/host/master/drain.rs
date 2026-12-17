//! Drain runners before changing the host, and bring them back afterwards, so that CI is not
//! disturbed by an update: a running job is never interrupted (unless forced), and jobs that
//! arrive meanwhile wait on GitHub until the runners are back.
//!
//! Guarantee: every runner service that is enabled is running again when the update ends,
//! however it ends: normally or on a failed step (the last step, or `finish`); on SIGINT, SIGHUP,
//! SIGTERM or SIGPIPE (the program stops its step and then restores); on SIGKILL, power loss or a
//! crash the state below stays on disk, and runyard-wreck.timer (at boot and every 2 minutes)
//! and the next update bring the runners back.
//!
//! State in /var/lib/runyard/maintenance/: `state` says what is happening and which process
//! does it (read by status and doctor), `drained` lists the units stopped, `frozen` the units
//! frozen for a moment while they are checked, `cancelled` jobs that a stop cut off.
//!
//! No job is cut off by a stop: a runner is stopped only after it was frozen (systemctl freeze:
//! the cgroup freezer, so its listener can take no new job) and then found idle twice, by its
//! Runner.Worker process and by its journal of this run (a "Running job" line without its
//! "completed" line). Before 0.7.0 the check and the stop were seconds apart, and a job that
//! arrived in between was lost (host-a, 2026-12-11 11:49Z).

use crate::host::{Out, Paths, nap, secs_or, uptime};
use crate::sys;
use std::fs;
use std::path::Path;

fn lines(p: &Path) -> Vec<String> {
    fs::read_to_string(p)
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn add_line(p: &Path, s: &str) {
    if !lines(p).iter().any(|l| l == s) {
        crate::host::update::steps::append(p, s);
    }
}

fn remove_line(p: &Path, s: &str) {
    let rest: Vec<String> = lines(p).into_iter().filter(|l| l != s).collect();
    if rest.is_empty() {
        let _ = fs::remove_file(p);
    } else {
        let _ = fs::write(p, rest.join("\n") + "\n");
    }
}

fn first_words(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(String::from)
        .collect()
}

/// `systemctl list-units` of every runner unit with extra options.
pub fn list_runner_units(opts: &[&str]) -> String {
    let mut args = vec!["list-units"];
    args.extend(crate::instance::UNIT_PATTERNS);
    args.extend(opts);
    args.extend(["--plain", "--no-legend"]);
    sys::capture("systemctl", &args).stdout
}

pub fn units_active() -> Vec<String> {
    first_words(&list_runner_units(&["--state=active"]))
}

/// Enabled runner units. systemctl list-unit-files shows a template, not its instances, so those
/// come from the root-owned records and `is-enabled`.
pub fn units_enabled() -> Vec<String> {
    let mut v: Vec<String> = vec![];
    let p = Paths::get();
    let mut tmpl: Vec<String> = fs::read_dir(&p.records)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".unit"))
                .filter_map(|e| {
                    crate::instance::read_untrusted(&e.path(), 512)
                        .ok()
                        .and_then(|t| t.lines().next().map(|l| l.trim().to_string()))
                })
                .filter(|u| crate::instance::is_template_unit(u))
                .collect()
        })
        .unwrap_or_default();
    tmpl.sort();
    tmpl.dedup();
    for u in tmpl {
        if sys::capture("systemctl", &["is-enabled", "-q", &u]).ok {
            v.push(u);
        }
    }
    v
}

fn show(unit: &str, prop: &str) -> String {
    sys::capture("systemctl", &["show", "-p", prop, "--value", unit])
        .stdout
        .trim()
        .to_string()
}

/// The unit's cgroup freezer state as systemd reports it ("running", "frozen", "freezing", ...).
pub fn freezer_state(unit: &str) -> String {
    show(unit, "FreezerState")
}

/// Runner units that are loaded and not "running" in the freezer sense: frozen, or on the way.
/// A frozen runner holds its GitHub session but cannot take or run a job.
pub fn frozen_runners() -> Vec<String> {
    first_words(&list_runner_units(&["--all"]))
        .into_iter()
        .filter(|u| crate::instance::is_template_unit(u))
        .filter(|u| {
            let f = freezer_state(u);
            !f.is_empty() && f != "running"
        })
        .collect()
}

/// Thaw every frozen runner unit, whatever froze it. Only for callers that know no safe stop is
/// between its freeze and its stop: they hold the lock of runyard-master and no drain is under way.
pub fn thaw_stray(out: &mut dyn Out) {
    for u in frozen_runners() {
        let o = sys::capture("systemctl", &["thaw", &u]);
        if o.ok {
            out.line(&format!(
                "thawed {u}: it was left frozen and could take no job"
            ));
        } else {
            out.line(&format!(
                "could not thaw {u}: {} (it can take no job; see journalctl -u {u} -n 50)",
                o.stderr.trim()
            ));
        }
    }
}

/// Drop systemd's record of runner units whose unit file is gone (a removed runner whose service
/// failed before it was removed): they are listed as "not-found failed" until then, and stand for
/// nothing that runs.
pub fn forget_gone_units(out: &mut dyn Out) {
    for l in list_runner_units(&["--all"]).lines() {
        if let [u, "not-found", "failed" | "inactive", ..] =
            l.split_whitespace().collect::<Vec<_>>().as_slice()
            && crate::instance::is_template_unit(u)
            && sys::capture("systemctl", &["reset-failed", u]).ok
        {
            out.line(&format!("forgot {u}: its unit file is gone"));
        }
    }
}

/// The runner of this unit has a Runner.Worker process: it runs a job.
pub fn worker_busy(unit: &str) -> bool {
    let user = show(unit, "User");
    !user.is_empty() && sys::capture("pgrep", &["-u", &user, "-f", "Runner.Worker"]).ok
}

/// The journal of the unit's current run (its invocation), or of the unit if that is unknown.
fn journal(unit: &str, invocation: &str) -> String {
    let mut args = vec!["-u", unit, "-n", "300", "--no-pager", "-o", "cat"];
    let filter = format!("_SYSTEMD_INVOCATION_ID={invocation}");
    if !invocation.is_empty() {
        args.push(&filter);
    }
    sys::capture("journalctl", &args).stdout
}

/// A job the runner announced in this run ("Running job: X") and has not reported as completed.
pub fn open_job(unit: &str, invocation: &str) -> Option<String> {
    let jobs = crate::instance::parse_jobs(&journal(unit, invocation));
    jobs.last()
        .filter(|j| j.result.is_none())
        .map(|j| j.name.clone())
}

/// The job a runner unit is running and when it started (the runner's UTC time), from its journal.
pub fn running_job(unit: &str) -> Option<crate::instance::Job> {
    crate::instance::parse_jobs(&journal(unit, ""))
        .pop()
        .filter(|j| j.result.is_none())
}

/// "waiting for owner/repo #1: <job> (started 16:21 UTC)".
pub fn waiting_line(unit: &str, job: Option<crate::instance::Job>) -> String {
    let who = crate::instance::display_of_unit(unit);
    match job {
        None => format!("waiting for {who} to finish its job"),
        Some(j) => {
            // "2026-12-12 16:21:05Z" -> "16:21 UTC"
            let at = j
                .started
                .split_whitespace()
                .nth(1)
                .and_then(|t| t.get(..5))
                .map(|t| format!(" (started {t} UTC)"))
                .unwrap_or_default();
            format!("waiting for {who}: {}{at}", j.name)
        }
    }
}

/// Runner units by repository: "a/b #1, #2; c/d #1" (other units by name).
pub fn compact(units: &[String]) -> String {
    let mut groups: Vec<(String, Vec<String>)> = vec![];
    for u in units {
        let shown = crate::instance::display_of_unit(u);
        let (repo, n) = match shown.rsplit_once(" #") {
            Some((r, n)) if n.chars().all(|c| c.is_ascii_digit()) => {
                (r.to_string(), format!("#{n}"))
            }
            _ => (shown.clone(), String::new()),
        };
        match groups.iter_mut().find(|g| g.0 == repo && !n.is_empty()) {
            Some(g) => g.1.push(n),
            None => groups.push((repo, vec![n])),
        }
    }
    groups
        .into_iter()
        .map(|(r, ns)| {
            let ns: Vec<String> = ns.into_iter().filter(|n| !n.is_empty()).collect();
            if ns.is_empty() {
                r
            } else {
                format!("{r} {}", ns.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The units as `owner/repo #n`, comma-separated.
fn shown(units: &[String]) -> String {
    units
        .iter()
        .map(|u| crate::instance::display_of_unit(u))
        .collect::<Vec<_>>()
        .join(", ")
}

fn busy(unit: &str, invocation: &str) -> bool {
    worker_busy(unit) || open_job(unit, invocation).is_some() || acknowledged(unit)
}

/// The listener took a job just now: its log (the newest `_diag/Runner_*.log`) acknowledged a job
/// request in the last [`ACK_SECS`] seconds. It does so seconds before it says "Running job" and
/// starts Runner.Worker; a seat taken from it in between cut the job off unseen (2026-12-14, a job
/// of zero steps that GitHub ended 10 minutes later). Only a recent line counts: a job can write
/// to `_diag` too, and a line it leaves there must not hold the seat for long.
fn acknowledged(unit: &str) -> bool {
    let wd = show(unit, "WorkingDirectory");
    !wd.is_empty()
        && newest_runner_log(&Path::new(&wd).join("_diag"))
            .is_some_and(|t| took_a_job(&t, super::demand::now_epoch()))
}

/// How long an acknowledged job request counts: by then Runner.Worker runs, or there is no job.
const ACK_SECS: i64 = 60;

/// The text of the newest Runner_*.log in `diag` (its last 256 KiB).
fn newest_runner_log(diag: &Path) -> Option<String> {
    let newest = fs::read_dir(diag)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("Runner_") && n.ends_with(".log")
        })
        .max_by_key(|e| e.file_name())?;
    let t = fs::read(newest.path()).ok()?;
    let from = t.len().saturating_sub(256 * 1024);
    Some(String::from_utf8_lossy(t.get(from..).unwrap_or_default()).into_owned())
}

/// A listener's log says it took a job in the [`ACK_SECS`] seconds before `now` (a line dated
/// later than now is not believed).
fn took_a_job(log: &str, now: i64) -> bool {
    log.lines()
        .filter(|l| l.contains("Acknowledging runner request"))
        // [2026-12-14 19:08:25Z INFO BrokerMessageListener] Acknowledging runner request '...'.
        .filter_map(|l| {
            let stamp = l.strip_prefix('[')?.get(..20)?.trim_end_matches('Z');
            super::demand::parse_expiry(&format!("{stamp} UTC"))
        })
        .any(|t| t <= now + 5 && now - t <= ACK_SECS)
}

/// Is the runner of this unit running a job now?
pub fn busy_now(unit: &str) -> bool {
    busy(unit, &show(unit, "InvocationID"))
}

pub fn set_state(p: &Paths, text: &str) {
    let _ = crate::host::mkdir_mode(&p.drain_dir, 0o755);
    let me = std::process::id();
    let body = format!(
        "{text} since {}\npid {me} {}\n",
        crate::host::now_utc("%Y-%m-%d %H:%M:%SZ"),
        crate::host::proc_start(me).unwrap_or_default()
    );
    let _ = crate::host::write_atomic(&p.drain_dir.join("state"), body.as_bytes(), 0o644);
}

/// A recorded owner process (update or OS maintenance) is still running.
pub fn owner_alive(p: &Paths) -> bool {
    let state = lines(&p.drain_dir.join("state"));
    let Some(rest) = state.iter().find_map(|l| l.strip_prefix("pid ")) else {
        return false;
    };
    let mut w = rest.split_whitespace();
    let pid = w.next().unwrap_or("");
    crate::host::owner_alive(pid, w.next())
}

pub fn state_present(p: &Paths) -> bool {
    ["drained", "state", "frozen"]
        .iter()
        .any(|f| p.drain_dir.join(f).exists())
        || p.legacy_dir.join("drained").exists()
        || p.legacy_dir.join("maintenance").exists()
}

pub fn leftover(p: &Paths) -> bool {
    state_present(p) && !owner_alive(p)
}

fn thaw_all(p: &Paths, out: &mut dyn Out) {
    for u in lines(&p.drain_dir.join("frozen")) {
        let _ = sys::capture("systemctl", &["thaw", &u]);
        out.line(&format!("thawed {u}"));
    }
    let _ = fs::remove_file(p.drain_dir.join("frozen"));
}

/// At the start of an update: take over runners left stopped by an interrupted one (they are
/// started again at the end of this update, with the new files).
pub fn adopt_leftover(p: &Paths, out: &mut dyn Out) {
    if !leftover(p) {
        return;
    }
    // Claim the state first, so that runyard-wreck.timer leaves it to this update.
    set_state(p, "updating (taking over from an interrupted update)");
    thaw_all(p, out);
    let drained = p.drain_dir.join("drained");
    let mut n = 0;
    let mut all = lines(&drained);
    for u in lines(&p.legacy_dir.join("drained")) {
        if !all.contains(&u) {
            all.push(u);
        }
    }
    for u in &all {
        n += 1;
        add_line(&drained, u);
    }
    let _ = fs::File::options().create(true).append(true).open(&drained);
    let _ = fs::remove_file(p.legacy_dir.join("drained"));
    let _ = fs::remove_file(p.legacy_dir.join("maintenance"));
    out.line(&format!(
        "found {n} runner(s) left stopped by an interrupted update; they are started again at the end of this one"
    ));
}

/// Stop UNIT: recorded first, so that an interruption at any point still brings it back.
/// False if it could not be stopped (it is then running, thawed, and not recorded as stopped).
fn stop(p: &Paths, unit: &str, why: &str, out: &mut dyn Out) -> bool {
    stop_as(p, unit, why, Some(&p.drain_dir.join("frozen")), out)
}

/// `frozen` is the drain's list (the unit is recorded in `drained` too), or None for a single stop
/// outside a drain (its list is single_frozen).
///
/// The unit is thawed right before the stop: a frozen unit is not reliably stopped (on the first
/// host, systemd 259, every frozen runner stayed active and frozen through `systemctl stop`, and
/// the start that followed did nothing because the unit was still active). The stop is then
/// checked: the unit must be inactive or failed afterwards.
fn stop_as(p: &Paths, unit: &str, why: &str, frozen: Option<&Path>, out: &mut dyn Out) -> bool {
    let list = frozen
        .map(Path::to_path_buf)
        .unwrap_or_else(|| single_frozen(p));
    if frozen.is_some() {
        add_line(&p.drain_dir.join("drained"), unit);
    }
    let thaw = sys::capture("systemctl", &["thaw", unit]);
    let o = sys::capture("systemctl", &["stop", unit]);
    let after = sys::capture("systemctl", &["is-active", unit]).stdout;
    let after = after.trim();
    remove_line(&list, unit);
    if !o.ok
        || matches!(
            after,
            "active" | "activating" | "deactivating" | "reloading"
        )
    {
        if frozen.is_some() {
            remove_line(&p.drain_dir.join("drained"), unit);
        }
        // whatever happened, a unit that is still up must not stay frozen
        let _ = sys::capture("systemctl", &["thaw", unit]);
        let mut why_not = o.stderr.trim().to_string();
        if why_not.is_empty() && !thaw.ok {
            why_not = format!("thaw before the stop failed: {}", thaw.stderr.trim());
        }
        if why_not.is_empty() {
            why_not = "no error from systemctl".into();
        }
        out.line(&format!(
            "could not stop {unit}: it is still {after} ({why_not}); it keeps running and taking jobs"
        ));
        return false;
    }
    if why.is_empty() {
        out.line(&format!("stopped {unit}"));
    } else {
        out.line(&format!("stopped {unit} ({why})"));
    }
    true
}

/// Freeze the units, check them again, and stop them all if none is busy; otherwise thaw them
/// all. Returns true if they were stopped. A job that still slipped in (announced in the moment
/// before the freeze, seen only after the stop) is reported and recorded in `cancelled`.
/// Err if a runner could not be stopped (each one is reported; it keeps running).
fn stop_if_idle(p: &Paths, units: &[String], why: &str, out: &mut dyn Out) -> Result<bool, String> {
    stop_if_idle_as(p, units, why, true, out)
}

/// The units frozen by a single stop (pausing a runner, removing one): kept apart from a drain's
/// state, which would make the host look like it is being updated.
pub fn single_frozen(p: &Paths) -> std::path::PathBuf {
    p.var_lib.join("frozen-single")
}

/// Thaw units left frozen by a single stop that was killed between its freeze and its stop.
/// The caller holds the lock of runyard-master.
pub fn thaw_single(p: &Paths, out: &mut dyn Out) {
    let f = single_frozen(p);
    for u in lines(&f) {
        let _ = sys::capture("systemctl", &["thaw", &u]);
        out.line(&format!("thawed {u} (left frozen by an interrupted stop)"));
    }
    let _ = fs::remove_file(f);
}

/// For removing a runner for good: stop it the same safe way, if it is idle, without recording it
/// for a restore. False if it is busy (nothing is changed then).
/// Takes the lock of runyard-master, so that runyard-master does not pause or resume the unit meanwhile.
pub fn stop_for_removal(p: &Paths, unit: &str, out: &mut dyn Out) -> bool {
    let _l = super::lock(p, true);
    stop_idle_single(p, unit, out)
}

/// Stop one unit the safe way if it is idle, not recorded for a restore. The caller holds the
/// balance lock.
pub fn stop_idle_single(p: &Paths, unit: &str, out: &mut dyn Out) -> bool {
    if !sys::capture("systemctl", &["is-active", "-q", unit]).ok {
        return true;
    }
    stop_if_idle_as(p, &[unit.to_string()], "", false, out).unwrap_or(false)
}

fn stop_if_idle_as(
    p: &Paths,
    units: &[String],
    why: &str,
    record: bool,
    out: &mut dyn Out,
) -> Result<bool, String> {
    let inv: Vec<String> = units.iter().map(|u| show(u, "InvocationID")).collect();
    if units.iter().zip(&inv).any(|(u, i)| busy(u, i)) {
        return Ok(false);
    }
    let frozen = if record {
        p.drain_dir.join("frozen")
    } else {
        single_frozen(p)
    };
    let _ = crate::host::mkdir_mode(frozen.parent().unwrap_or(Path::new("/")), 0o755);
    // Only a running unit is frozen: systemd refuses to freeze one that is starting, failed or
    // gone, and there is no listener in it to hold back anyway.
    let mut not_frozen: Vec<String> = vec![];
    for u in units {
        let state = sys::capture("systemctl", &["is-active", u]).stdout;
        if state.trim() != "active" {
            continue;
        }
        add_line(&frozen, u);
        let o = sys::capture("systemctl", &["freeze", u]);
        if !o.ok {
            not_frozen.push(format!("{u} ({})", o.stderr.trim()));
        }
    }
    if units.iter().zip(&inv).any(|(u, i)| busy(u, i)) {
        for u in units {
            let _ = sys::capture("systemctl", &["thaw", u]);
            remove_line(&frozen, u);
        }
        out.line("a job arrived just now; waiting for it");
        return Ok(false);
    }
    if !not_frozen.is_empty() {
        out.line(&format!(
            "could not freeze {}; they are stopped after a second check instead",
            not_frozen.join(", ")
        ));
    }
    let mut failed = vec![];
    for u in units {
        if !stop_as(p, u, why, record.then_some(frozen.as_path()), out) {
            failed.push(u.clone());
        }
    }
    for (u, i) in units.iter().zip(&inv) {
        let job = open_job(u, i)
            .or_else(|| acknowledged(u).then(|| "a job it had just taken".to_string()));
        if let Some(job) = job {
            let line = format!("{} {u}: {job}", crate::host::now_utc("%Y-%m-%d %H:%M:%SZ"));
            note_cancelled(p, &line);
            out.line(&format!(
                "WARNING: {u} took the job \"{job}\" in the moment it was stopped; that job was cancelled (re-run it on GitHub)"
            ));
        }
    }
    if failed.is_empty() {
        Ok(true)
    } else {
        Err(format!("could not stop {}", failed.join(" ")))
    }
}

/// Stop every active runner unit without cutting a job off: idle runners at once, busy ones as
/// soon as their job ends. No runner takes a new job once the drain has begun, so the drain lasts
/// as long as the longest job that was already running, however busy CI is (0.8.1 let idle
/// runners keep taking jobs until all were idle at the same moment, which a busy CI postponed
/// again and again; seen on the first host, 2026-12-11). Jobs that arrive meanwhile wait on GitHub.
/// Err on timeout (nothing is forced) or on a signal.
/// `hint`: said once under the first jobs it waits for (what the one watching can do), or "".
pub fn drain_all(
    p: &Paths,
    timeout: u64,
    force: bool,
    hint: &str,
    out: &mut dyn Out,
) -> Result<(), String> {
    set_state(p, "draining");
    // A pause or resume by runyard-master that is under way ends first; after it, runyard-master sees
    // the state above and leaves the runners alone until the restore.
    drop(super::lock(p, true));
    let _ = fs::File::options()
        .create(true)
        .append(true)
        .open(p.drain_dir.join("drained"));
    let units = units_active();
    if units.is_empty() {
        out.line("no runner services active");
        set_state(p, "updating");
        return Ok(());
    }
    if force {
        let mut failed = vec![];
        for u in &units {
            let ok = if worker_busy(u) {
                stop(p, u, "forced: its running job was cancelled", out)
            } else {
                stop(p, u, "", out)
            };
            if !ok {
                failed.push(u.clone());
            }
        }
        if !failed.is_empty() {
            return Err(format!("could not stop {}", failed.join(" ")));
        }
        set_state(p, "updating");
        out.note(&format!(
            "stopped {} runner service(s) (forced); new jobs wait on GitHub",
            units.len()
        ));
        return Ok(());
    }
    // A runner whose job ended is online and idle until this loop stops it, and may take the next
    // queued job in that moment (seen on a host with a busy queue: the drain then waits for that
    // job too). A short look keeps that moment short; stop_if_idle still keeps a job it took.
    let poll = secs_or("RUNYARD_DRAIN_POLL", 2.0);
    let start = uptime();
    let deadline = start + timeout as f64;
    let mut last_said = start;
    let mut said = String::new();
    loop {
        let now = uptime();
        let drained = lines(&p.drain_dir.join("drained"));
        let left: Vec<String> = units
            .iter()
            .filter(|u| !drained.contains(u))
            .cloned()
            .collect();
        if left.is_empty() {
            break;
        }
        let (busy_l, idle_l): (Vec<String>, Vec<String>) = left
            .iter()
            .cloned()
            .partition(|u| busy(u, &show(u, "InvocationID")));
        if !idle_l.is_empty() {
            let why = if busy_l.is_empty() {
                ""
            } else {
                "idle; it takes no new job during the update"
            };
            if stop_if_idle(p, &idle_l, why, out)? && busy_l.is_empty() {
                continue;
            }
        }
        if now >= deadline {
            out.line(&format!(
                "timeout: still running a job after {timeout} s: {}",
                shown(&busy_l)
            ));
            out.line(
                "nothing was forced; re-run when the job has finished, or with --force to cancel it",
            );
            return Err(format!("drain timed out after {timeout} s"));
        }
        // One line per job when the set of busy runners changes, then one every 5 minutes.
        let key = busy_l.join(" ");
        if !busy_l.is_empty() && key != said {
            let first = said.is_empty();
            said = key;
            last_said = now;
            for u in &busy_l {
                out.line(&waiting_line(u, running_job(u)));
            }
            if first {
                out.line("no job is cut off: each runner stops when its job ends; to go on sooner, cancel the job on GitHub");
                if !hint.is_empty() {
                    out.line(hint);
                }
            }
        } else if now - last_said >= 300.0 {
            last_said = now;
            out.line(&format!(
                "still waiting after {} min for {} job(s): {}",
                ((now - start) / 60.0) as u64,
                busy_l.len(),
                shown(&busy_l)
            ));
        }
        if !nap(poll) {
            return Err("interrupted".into());
        }
    }
    set_state(p, "updating");
    out.note(&format!(
        "stopped {} runner service(s) after {} s of waiting; new jobs wait on GitHub",
        lines(&p.drain_dir.join("drained")).len(),
        (uptime() - start) as u64
    ));
    Ok(())
}

/// Start every unit stopped by a drain and every other enabled runner unit, check that each
/// stays up, and clear the state. Safe to call more than once. Err lists the units not running,
/// one "NOT running: <unit> ..." line each (also printed).
pub fn restore(p: &Paths, out: &mut dyn Out) -> Result<(), Vec<String>> {
    thaw_all(p, out);
    // No stop is under way now (the drain is over), so a frozen runner is left over.
    thaw_stray(out);
    forget_gone_units(out);
    let mut units: Vec<String> = vec![];
    for u in lines(&p.drain_dir.join("drained"))
        .into_iter()
        .chain(lines(&p.legacy_dir.join("drained")))
        .chain(units_enabled())
    {
        if !units.contains(&u) {
            units.push(u);
        }
    }
    let clear = || {
        for f in ["drained", "state", "frozen"] {
            let _ = fs::remove_file(p.drain_dir.join(f));
        }
        let _ = fs::remove_file(p.legacy_dir.join("drained"));
        let _ = fs::remove_file(p.legacy_dir.join("maintenance"));
    };
    if units.is_empty() {
        clear();
        out.line("no runner services to start");
        return Ok(());
    }
    for u in &units {
        // --no-block: a runner waits for a seat before it starts (seats.rs)
        let _ = sys::capture("systemctl", &["--no-block", "start", u]);
    }
    std::thread::sleep(std::time::Duration::from_secs_f64(secs_or(
        "RUNYARD_RESTORE_WAIT",
        5.0,
    )));
    let mut bad = vec![];
    let (mut online, mut starting, mut standby) = (vec![], vec![], vec![]);
    for u in &units {
        let st = sys::capture("systemctl", &["is-active", u]).stdout;
        let fz = freezer_state(u);
        if !fz.is_empty() && fz != "running" {
            out.line(&format!(
                "NOT running: {u} is {fz} and can take no job (systemctl thaw {u}; see journalctl -u {u} -n 50)"
            ));
            bad.push(u.clone());
        } else if st.trim() == "active" {
            online.push(u.clone());
        } else if st.trim() == "activating" {
            starting.push(u.clone());
        } else if st.trim() == "inactive" && super::seats::is_standby(u) {
            standby.push(u.clone());
        } else {
            out.line(&format!("NOT running: {u} (see journalctl -u {u} -n 50)"));
            bad.push(u.clone());
        }
    }
    for (list, what) in [
        (&online, "online"),
        (&starting, "starting"),
        (
            &standby,
            "on standby, offline until runyard-master gives a seat",
        ),
    ] {
        if !list.is_empty() {
            out.line(&format!("{what}: {}", compact(list)));
        }
    }
    clear();
    if bad.is_empty() { Ok(()) } else { Err(bad) }
}

/// For runyard-wreck.timer: bring back runners left stopped by an update that died.
pub fn recover(p: &Paths, out: &mut dyn Out) -> Result<(), Vec<String>> {
    if !leftover(p) {
        return Ok(());
    }
    let what = lines(&p.drain_dir.join("state"))
        .into_iter()
        .next()
        .unwrap_or_else(|| "state unknown".into());
    out.line(&format!(
        "runners were left stopped by an interrupted update ({what}); starting them"
    ));
    restore(p, out)
}

/// Jobs a stop cut off (recorded by stop_if_idle), newest last.
/// How long `status` names a job that a stop cut off: long enough to be seen and re-run. GitHub
/// shows the job as cancelled, and runyard-master's journal keeps the line.
pub const CANCELLED_SHOWN_SECS: i64 = 24 * 3600;

/// How long the file keeps a line: older ones are dropped when a new one is written.
const CANCELLED_KEPT_SECS: i64 = 30 * 24 * 3600;

/// The jobs a stop cut off in the last [`CANCELLED_SHOWN_SECS`], oldest first.
pub fn cancelled(p: &Paths) -> Vec<String> {
    within(
        lines(&p.drain_dir.join("cancelled")),
        super::demand::now_epoch(),
        CANCELLED_SHOWN_SECS,
    )
}

/// Record a job that a stop cut off, dropping lines older than [`CANCELLED_KEPT_SECS`].
fn note_cancelled(p: &Paths, line: &str) {
    let f = p.drain_dir.join("cancelled");
    let mut kept = within(lines(&f), super::demand::now_epoch(), CANCELLED_KEPT_SECS);
    kept.push(line.to_string());
    let body: String = kept.iter().map(|l| format!("{l}\n")).collect();
    let _ = crate::host::write_atomic(&f, body.as_bytes(), 0o644);
}

/// The lines ("YYYY-MM-DD HH:MM:SSZ ...") written less than `secs` before `now`. A line without
/// a time, or with one more than 5 minutes ahead, is not runyard's: left out.
fn within(lines: Vec<String>, now: i64, secs: i64) -> Vec<String> {
    lines
        .into_iter()
        .filter(|l| {
            l.get(..20)
                .and_then(|t| super::demand::epoch_of(&t.replacen(' ', "T", 1)))
                .is_some_and(|at| at <= now + 300 && now - at < secs)
        })
        .collect()
}

#[cfg(test)]
mod cancelled_tests {
    #[test]
    fn a_cancelled_job_is_shown_for_a_day_then_left_out() {
        let at = super::super::demand::epoch_of("2026-12-14T19:08:28Z").unwrap_or_default();
        let l = vec![
            "2026-12-14 19:08:28Z runyard-runner@example.A.jl.4.service: test".to_string(),
            "not a line of runyard's".to_string(),
        ];
        assert_eq!(
            super::within(l.clone(), at + 3600, super::CANCELLED_SHOWN_SECS).len(),
            1
        );
        assert!(super::within(l.clone(), at + 3 * 86400, super::CANCELLED_SHOWN_SECS).is_empty());
        assert!(
            super::within(l, at - 3600, super::CANCELLED_SHOWN_SECS).is_empty(),
            "from the future"
        );
    }
}

#[cfg(test)]
mod waiting_tests {
    use crate::instance::Job;

    #[test]
    fn units_are_listed_by_repository() {
        let u = |k: &str| format!("runyard-runner@{k}.service");
        assert_eq!(
            super::compact(&[
                u("example.A.jl.1"),
                u("example.A.jl.2"),
                u("example.b.3"),
                "other.service".into()
            ]),
            "example/A.jl #1, #2; example/b #3; other.service"
        );
    }

    #[test]
    fn a_waiting_line_names_the_runner_as_owner_repo_n_and_when_its_job_started() {
        let j = Job {
            name: "test (studies) - 1.13 - ubuntu-latest".into(),
            started: "2026-12-12 16:21:05Z".into(),
            result: None,
            finished: None,
        };
        assert_eq!(
            super::waiting_line("runyard-runner@example.A.jl.2.service", Some(j)),
            "waiting for example/A.jl #2: test (studies) - 1.13 - ubuntu-latest (started 16:21 UTC)"
        );
        assert_eq!(
            super::waiting_line("runyard-runner@example.A.jl.2.service", None),
            "waiting for example/A.jl #2 to finish its job"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listener_that_acknowledged_a_job_request_is_busy() {
        let d = std::env::temp_dir().join(format!("runyard-diag-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        assert_eq!(newest_runner_log(&d), None);
        let now = super::super::demand::parse_expiry("2026-12-14 19:08:28 UTC").unwrap();
        let ack = |at: &str| {
            format!(
                "[2026-12-14 {at}Z INFO BrokerMessageListener] Acknowledging runner request '22e8786c'.\n"
            )
        };
        let listening = "[2026-12-14 19:06:51Z INFO Terminal] WRITE LINE: 2026-12-14 19:06:51Z: Listening for Jobs\n";
        // an earlier run took a job; this run only listens; a worker's log is not the listener's
        fs::write(d.join("Runner_20261214-190600-utc.log"), ack("19:08:20")).unwrap();
        fs::write(d.join("Runner_20261214-190647-utc.log"), listening).unwrap();
        fs::write(d.join("Worker_20261214-190700-utc.log"), ack("19:08:25")).unwrap();
        assert!(!took_a_job(&newest_runner_log(&d).unwrap(), now));
        // it acknowledges one: busy, before "Running job" and Runner.Worker
        fs::write(
            d.join("Runner_20261214-190647-utc.log"),
            format!("{listening}{}", ack("19:08:25")),
        )
        .unwrap();
        assert!(took_a_job(&newest_runner_log(&d).unwrap(), now));
        // a minute later it counts no more (Runner.Worker tells by then)
        assert!(!took_a_job(&ack("19:08:25"), now + 61));
        // a line dated later than now (one a job left) is not believed
        assert!(!took_a_job(&ack("19:20:00"), now));
        assert!(!took_a_job("[garbage] Acknowledging runner request\n", now));
        let _ = fs::remove_dir_all(&d);
    }
}
