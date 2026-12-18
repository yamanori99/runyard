//! Seats: a runner is online on GitHub only while it has a free seat.
//!
//! GitHub hands a job to any idle online runner whose labels match, and several at the same moment
//! when jobs come in a burst; it does not know this host's limit on concurrent jobs. A runner that
//! takes a job without a free seat makes the job wait on this host, and the wait counts against the
//! job's timeout. So the number of runners that are online never exceeds the limit:
//!
//! - Every runner unit runs `host seat-check %n` before anything else (ExecCondition, as root). It
//!   takes a seat at once if one is free for the unit, and otherwise ends with 1: systemd then
//!   skips the start without calling it a failure, and the runner stays offline on standby (its
//!   unit inactive, nothing running). GitHub keeps the repository's jobs queued meanwhile, or sends
//!   them to another host. Each path that starts a runner (boot, add, start, an update's restore,
//!   a plain `systemctl start`) goes through it.
//! - runyard-master (runyard-master.service, master.rs) is the only process that waits: it starts
//!   a runner on standby when a seat is free for it, and moves a seat from an idle runner to one
//!   on standby when another repository needs it. The decisions are runyard_scheduler::seats.
//! - A runner holding a seat has a seat whenever it takes a job, because every online runner
//!   holds a seat and there are one seat per job.
//!
//! State in /run/runyard-seats (tmpfs, empty after a reboot): `seat.<unit>` (claimed, uptime),
//! `wait.<unit>` (on standby since, uptime), `grant.<unit>` (a seat runyard-master keeps for a unit
//! it is starting, since), `.lock`. A seat whose unit is no longer starting or running is stale
//! and dropped; so is a standby whose unit is gone or failed, and a grant older than GRANT_TTL.

use crate::host::{Paths, say};
use crate::sys;
use std::collections::BTreeMap;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// The file that says why free seats are not given (`held-back`): `<epoch since> <why>`, for
/// status and doctor. Kept, with its first time, while the kind of reason stays; removed when
/// none.
pub const HELD_BACK: &str = "held-back";

pub fn note_held_back(d: &Path, why: Option<&str>) {
    let f = d.join(HELD_BACK);
    let Some(why) = why else {
        let _ = fs::remove_file(&f);
        return;
    };
    let old = fs::read_to_string(&f).unwrap_or_default();
    let since = match old.split_once(' ') {
        // the same kind of reason (memory, disk, network): its numbers change as jobs run
        Some((t, w)) if w.split(':').next() == why.split(':').next() => t.to_string(),
        _ => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|x| x.as_secs())
            .unwrap_or(0)
            .to_string(),
    };
    let _ = fs::write(&f, format!("{since} {why}\n"));
}

pub fn dir() -> PathBuf {
    PathBuf::from(
        crate::host::test_env("RUNYARD_SEAT_DIR").unwrap_or_else(|| "/run/runyard-seats".into()),
    )
}

/// The runners' ActiveState: active, activating, inactive (stopped, or on standby), ...
pub fn unit_states() -> BTreeMap<String, String> {
    super::drain::list_runner_units(&["--all"])
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let u = *w.first()?;
            crate::instance::valid_unit(u).then(|| {
                // UNIT LOAD ACTIVE SUB ...; a bare name (test stand-ins) counts as active
                (u.to_string(), w.get(2).unwrap_or(&"active").to_string())
            })
        })
        .collect()
}

fn running(state: Option<&String>) -> bool {
    matches!(
        state.map(String::as_str),
        Some("active" | "activating" | "reloading" | "deactivating")
    )
}

/// Runners of one repository: the unit name without its member number
/// (runyard-runner@o.r.2.service -> runyard-runner@o.r); any other name stands for itself.
pub fn group(unit: &str) -> String {
    let u = unit.strip_suffix(".service").unwrap_or(unit);
    match u.rsplit_once('.') {
        Some((head, _)) if crate::instance::is_template_unit(unit) => head.to_string(),
        _ => u.to_string(),
    }
}

fn read_list(d: &Path, prefix: &str) -> Vec<(String, f64)> {
    let mut v: Vec<(String, f64)> = fs::read_dir(d)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    let u = n.strip_prefix(prefix)?.to_string();
                    let t = fs::read_to_string(e.path())
                        .ok()
                        .and_then(|x| x.trim().parse().ok())
                        .unwrap_or(0.0);
                    crate::instance::valid_unit(&u).then_some((u, t))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    v
}

/// Seats in use: (unit, claimed at), for units that are starting or running.
pub fn holders(d: &Path, states: &BTreeMap<String, String>) -> Vec<(String, f64)> {
    read_list(d, "seat.")
        .into_iter()
        .filter(|(u, _)| running(states.get(u)))
        .collect()
}

/// Runners on standby: (unit, since), for units that are stopped (inactive, or unloaded by
/// systemd since).
pub fn waiters(d: &Path, states: &BTreeMap<String, String>) -> Vec<(String, f64)> {
    read_list(d, "wait.")
        .into_iter()
        .filter(|(u, _)| matches!(states.get(u).map(String::as_str), None | Some("inactive")))
        .collect()
}

/// Can the unit still be started? A runner on standby whose unit was removed is dropped. A removed
/// runner's unit is not "not-found": the template still stands, so systemd makes a unit of any
/// name from it, without the runner's drop-in and so without a command to start ("bad-setting").
/// Only a unit that loads as written counts.
pub fn exists(d: &Path, unit: &str) -> bool {
    let o = sys::capture("systemctl", &["show", "-p", "LoadState", "--value", unit]);
    let gone = o.ok && !startable(o.stdout.trim());
    // forgotten only when its runner is removed too: a recorded runner whose unit does not load
    // for a moment (its drop-in is being written again) keeps its standby and is passed over
    if gone && !recorded(&Paths::get(), unit) {
        forget(d, unit);
    }
    !gone
}

/// Does this host have a runner record for the unit (written at installation, removed with it)?
fn recorded(p: &Paths, unit: &str) -> bool {
    unit.strip_prefix(crate::runner_names::UNIT_PREFIX)
        .and_then(|r| r.strip_suffix(".service"))
        .is_some_and(|inst| p.records.join(format!("{inst}.unit")).is_file())
}

/// Forget what the seats keep about runners with no record on the host (removed). The removal
/// forgets them itself; this catches a file a role wrote about the runner after that (a look or
/// a decision taken just before the removal), which held the free seat or showed in doctor.
pub fn forget_removed(d: &Path, p: &Paths) {
    let Ok(rd) = fs::read_dir(d) else { return };
    let units: std::collections::BTreeSet<String> = rd
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let u = n[n.find(crate::runner_names::UNIT_PREFIX)?..].to_string();
            crate::instance::valid_unit(&u).then_some(u)
        })
        .collect();
    for u in units.iter().filter(|u| !recorded(p, u)) {
        forget(d, u);
    }
}

/// Is a unit of this LoadState one that `systemctl start` can start?
fn startable(load_state: &str) -> bool {
    load_state == "loaded"
}

/// Everything the seats keep about `unit` (its runner is removed): every file of the directory
/// named `<kind>.<unit>`. The seat, the standby, the grant, the mark to go first and the
/// environment of its jobs are written here; the job's size and name, its run and the mark of a
/// stop elsewhere (job_sizes.rs, job_link.rs, share.rs). A kind added later goes with them.
pub fn forget(d: &Path, unit: &str) {
    let end = format!(".{unit}");
    let Ok(rd) = fs::read_dir(d) else { return };
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().ends_with(&end) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Seats as the scheduler sees them (runyard_scheduler::seats).
pub fn as_seats(v: &[(String, f64)]) -> Vec<runyard_scheduler::seats::Seat> {
    v.iter()
        .map(|(u, t)| runyard_scheduler::seats::Seat {
            unit: u.clone(),
            group: group(u),
            since: *t,
        })
        .collect()
}

/// The waiters in the order they get seats (runyard_scheduler::seats::ranked).
pub fn ranked(
    waiters: &[(String, f64)],
    holders: &[(String, f64)],
    demand: Option<&runyard_scheduler::fresh::Fresh<BTreeMap<String, super::demand::Need>>>,
) -> Vec<String> {
    runyard_scheduler::seats::ranked(&as_seats(waiters), &as_seats(holders), demand)
}

/// Marks a runner that ended after its job and found no room to come back (seat-check): a job
/// GitHub handed it may wait for it, so it goes online first.
fn first_file(d: &Path, unit: &str) -> PathBuf {
    d.join(format!("first.{unit}"))
}

/// `ranked` with the runners marked by [`first_file`] in front (in their ranked order).
pub fn first_ranked(d: &Path, ranked: Vec<String>) -> Vec<String> {
    let (mut first, rest): (Vec<String>, Vec<String>) =
        ranked.into_iter().partition(|u| first_file(d, u).exists());
    first.extend(rest);
    first
}

/// A grant not taken within this many seconds lapses (the start it was for did not happen).
pub const GRANT_TTL: f64 = 120.0;

/// Drop seats of units that are no longer starting or running, standbys of units that are gone or
/// failed, and lapsed grants.
fn drop_stale(d: &Path, states: &BTreeMap<String, String>, me: &str) {
    for (u, _) in read_list(d, "seat.") {
        if u != me && !running(states.get(&u)) {
            let _ = fs::remove_file(d.join(format!("seat.{u}")));
        }
    }
    for (u, _) in read_list(d, "wait.") {
        // a unit on standby may be unloaded by systemd (not listed): it stays on standby; one
        // that failed, or runs, does not
        let keep = matches!(
            states.get(&u).map(String::as_str),
            None | Some("inactive" | "activating")
        );
        if u != me && !keep {
            let _ = fs::remove_file(d.join(format!("wait.{u}")));
        }
    }
    for (u, _) in read_list(d, "first.") {
        if u != me && !d.join(format!("wait.{u}")).exists() {
            let _ = fs::remove_file(first_file(d, &u));
        }
    }
    let now = crate::host::uptime();
    for (u, t) in read_list(d, "grant.") {
        if now - t > GRANT_TTL || running_with_seat(d, &u, states) {
            let _ = fs::remove_file(d.join(format!("grant.{u}")));
        }
    }
}

fn running_with_seat(d: &Path, u: &str, states: &BTreeMap<String, String>) -> bool {
    d.join(format!("seat.{u}")).exists() && running(states.get(u))
}

/// Seats runyard-master keeps for units it is starting: (unit, since).
pub fn grants(d: &Path) -> Vec<(String, f64)> {
    let now = crate::host::uptime();
    read_list(d, "grant.")
        .into_iter()
        .filter(|(_, t)| now - t <= GRANT_TTL)
        .collect()
}

/// Keep a seat for `unit`, which runyard-master starts next.
pub fn grant(d: &Path, unit: &str) {
    let _ = crate::host::write_atomic(
        &d.join(format!("grant.{unit}")),
        format!("{:.3}\n", crate::host::uptime()).as_bytes(),
        0o644,
    );
}

/// Put `unit` on standby (it was stopped to give its seat up): runyard-master starts it again when
/// a seat is for it.
pub fn standby(d: &Path, unit: &str) {
    let f = d.join(format!("wait.{unit}"));
    if !f.exists() {
        let _ = crate::host::write_atomic(
            &f,
            format!("{:.3}\n", crate::host::uptime()).as_bytes(),
            0o644,
        );
    }
}

/// Is `unit` on standby (stopped on purpose, waiting for a seat)?
pub fn is_standby(unit: &str) -> bool {
    dir().join(format!("wait.{unit}")).exists()
}

pub struct SeatLock(#[allow(dead_code)] fs::File);

pub fn lock(d: &Path) -> Option<SeatLock> {
    let _ = crate::host::mkdir_mode(d, 0o755);
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(d.join(".lock"))
        .ok()?;
    // SAFETY: flock on a descriptor we own; released when the file is dropped.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0).then_some(SeatLock(f))
}

/// The jobs of the unit's repository that wait on GitHub, as the journal names them when the
/// runner goes on standby: "; queued: <url> (5 min), ..." (at most 3), or "".
fn queued_here(unit: &str) -> String {
    let Some(st) = super::demand::load(&super::demand::state_path()) else {
        return String::new();
    };
    let Some(need) = st.groups.get(&group(unit)) else {
        return String::new();
    };
    let jobs: Vec<String> = need
        .jobs
        .iter()
        .take(3)
        .map(|j| format!("{} ({} min)", j.url, j.waited / 60))
        .collect();
    if jobs.is_empty() {
        String::new()
    } else {
        format!("; queued: {}", jobs.join(", "))
    }
}

/// Give up a seat (the unit is stopped for a turn, or removed).
pub fn release(d: &Path, unit: &str) {
    let _ = fs::remove_file(d.join(format!("seat.{unit}")));
}

/// `host seat-check UNIT`: the runner unit's ExecCondition. 0: the unit holds a seat and starts.
/// 1: no seat is free for it; systemd skips the start and the runner stays on standby. 2: not a
/// runner unit.
/// Is the runner's .env as registration left it (listener.rs, env_intact)? A runner whose
/// directory does not exist cannot start anyway.
fn runner_env(p: &Paths, unit: &str) -> Result<(), String> {
    let Some(key) = unit
        .strip_prefix(crate::runner_names::UNIT_PREFIX)
        .and_then(|r| r.strip_suffix(".service"))
    else {
        return Err(format!("{unit} is not a runner unit"));
    };
    let rd = crate::host::runner::instances::runner_root(p)?
        .join(key)
        .join("actions-runner");
    if !rd.is_dir() {
        return Ok(());
    }
    let env = crate::instance::read_untrusted(&rd.join(".env"), 1 << 20)
        .map_err(|e| format!("cannot read its .env: {e}"))?;
    crate::host::runner::listener::env_intact(&env)
}

pub fn check(unit: &str) -> i32 {
    if !crate::instance::is_runner_unit(unit) {
        crate::out::error(&format!("runyard: seat-check: not a runner unit: {unit}"));
        return 2;
    }
    let p = Paths::get();
    let d = dir();
    let mine_seat = d.join(format!("seat.{unit}"));
    let mine_wait = d.join(format!("wait.{unit}"));
    let mine_grant = d.join(format!("grant.{unit}"));
    let Some(_l) = lock(&d) else {
        // without the lock nothing can be counted; a start then fails rather than overrun the limit
        say("cannot lock the seats (/run/runyard-seats); not going online");
        return 1;
    };
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let states = unit_states();
    drop_stale(&d, &states, unit);
    // A seat left from this unit's previous run: the listener ended after its job (run --once)
    // or crashed, and systemd starts it again. It keeps the seat if memory for the job it may
    // take next can be had (M1, method E: the heaviest job queued for its repository), counted
    // apart from the limit. Without that check a runner that ran a light job came back for a
    // heavy one, and four heavy jobs ran on a budget for two (seen 2026-12-13). A job GitHub
    // handed it in the moment it ended (actions/runner leaves that message for the next start)
    // then waits until runyard-master starts it again, which it does first when room is made.
    let again = mine_seat.exists();
    let _ = fs::remove_file(&mine_seat);
    let intact = runner_env(&p, unit);
    let take = match (super::network::state(), super::enabled(&conf)) {
        // what the listener and its jobs get from the runner's .env: as registration left it
        _ if intact.is_err() => Err(format!(
            "{}; register it again (runyard sync, after removing it: sudo runyard remove {} --purge)",
            intact.as_ref().err().map_or("", String::as_str),
            crate::instance::display_of_unit(unit)
        )),
        // fail-closed: a job must not run where it could reach the LAN (network.rs)
        (super::network::State::Fail(e), _) => Err(format!("network: {e}")),
        (super::network::State::Unknown, _) => Err(
            "network: what jobs may reach has not been checked since boot; runyard-probe checks it within a minute, and runners start after it passed".into(),
        ),
        // a host that may run an old runyard with known faults takes no job (stale hosts)
        _ if crate::host::update::channel::fresh_here(&p, &conf).is_err() => {
            crate::host::update::channel::fresh_here(&p, &conf)
        }
        // also without a limit: a runner that ended after its job (run --once) and is started
        // again by systemd must not take another one while an update drains the runners
        _ if super::maintenance(&p) => {
            Err("an update or OS maintenance runs; the runners start again when it ends".into())
        }
        (_, None) => Ok(()),
        _ if again => {
            let online: Vec<String> = holders(&d, &states)
                .into_iter()
                .map(|x| x.0)
                .filter(|u| u != unit)
                .collect();
            let next = super::job_sizes::read_queue(unit);
            crate::host::observe::look::seen()
                .and_then(|seen| super::share::admission_for(&conf, &seen, &online, &[], next))
                .map_err(|e| {
                format!("{e}; runyard-master starts this runner again first when there is room")
            })
        }
        (_, Some(limit)) => {
            let h = holders(&d, &states);
            let others: Vec<String> = grants(&d)
                .into_iter()
                .map(|(u, _)| u)
                .filter(|u| u != unit)
                .collect();
            if mine_grant.exists() || h.len() + others.len() < limit as usize {
                // M1: a free seat is taken only if memory for a job's share can be had
                let online: Vec<String> = h
                    .iter()
                    .map(|x| x.0.clone())
                    .filter(|u| u != unit)
                    .collect();
                crate::host::observe::look::seen()
                    .and_then(|seen| super::share::admission(&conf, &seen, &online))
                    .map_err(|e| format!("{e}; runyard-master starts this runner when it is"))
            } else {
                let mut taken: Vec<&str> = h.iter().map(|x| x.0.as_str()).collect();
                taken.extend(others.iter().map(String::as_str));
                Err(format!(
                    "all {limit} seats of this host are held ({}); runyard-master starts this runner when a seat is free for it",
                    taken.join(" ")
                ))
            }
        }
    };
    match take {
        Ok(()) => {
            let _ = fs::remove_file(first_file(&d, unit));
            let _ = fs::remove_file(&mine_wait);
            let _ = fs::remove_file(&mine_grant);
            let _ = crate::host::write_atomic(
                &mine_seat,
                format!("{:.3}\n", crate::host::uptime()).as_bytes(),
                0o644,
            );
            // the default thread count of its jobs' tools, read by systemd when it starts the
            // listener (EnvironmentFile of the template); a workflow's env: still wins
            let online = holders(&d, &states).iter().filter(|x| x.0 != unit).count() as u32 + 1;
            let seats = super::enabled(&conf).unwrap_or(0);
            let n = runyard_scheduler::threads::threads(cpus(), online, seats);
            let env: String = runyard_scheduler::threads::environment(n)
                .into_iter()
                .map(|(k, v)| format!("{k}={v}\n"))
                .collect();
            let _ =
                crate::host::write_atomic(&d.join(format!("env.{unit}")), env.as_bytes(), 0o644);
            // what a job of this runner may use of the host (share.rs)
            let online: Vec<String> = holders(&d, &states)
                .into_iter()
                .map(|x| x.0)
                .filter(|u| u != unit)
                .collect();
            if again {
                say(
                    "started again after its job: keeps its seat (room for its next job can be had)",
                );
            }
            match super::share::apply(unit, &conf, &online) {
                Ok(s) => say(&format!(
                    "took a seat: going online; a job here gets: {}",
                    super::share::describe(&s)
                )),
                Err(e) => say(&format!(
                    "took a seat: going online; could not set the limits of a job ({e}); the limit of the unit file holds"
                )),
            }
            0
        }
        Err(why) => {
            standby(&d, unit);
            if again {
                // a job GitHub handed it may wait for it: it goes online first when there is room
                let _ = crate::host::write_atomic(&first_file(&d, unit), b"1\n", 0o644);
            }
            say(&format!(
                "on standby, offline on purpose: {why}{}",
                queued_here(unit)
            ));
            1
        }
    }
}

/// The logical CPUs this host has online.
fn cpus() -> u32 {
    // SAFETY: sysconf has no side effects.
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    u32::try_from(n).unwrap_or(1).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_that_found_no_room_after_its_job_goes_online_first() {
        let d = std::env::temp_dir().join(format!("runyard-first-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        let (a, b, c) = (
            "runyard-runner@acme.alpha.1.service",
            "runyard-runner@acme.beta.1.service",
            "runyard-runner@acme.gamma.1.service",
        );
        let ranked = vec![a.to_string(), b.to_string(), c.to_string()];
        assert_eq!(first_ranked(&d, ranked.clone()), ranked);
        let _ = fs::write(first_file(&d, c), "1\n");
        assert_eq!(
            first_ranked(&d, ranked),
            vec![c.to_string(), a.to_string(), b.to_string()]
        );
        // the mark goes with its standby
        drop_stale(&d, &BTreeMap::new(), a);
        assert!(!first_file(&d, c).exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_reason_seats_are_held_back_keeps_its_first_time_and_goes_with_it() {
        let d = std::env::temp_dir().join(format!("runyard-held-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        let f = d.join(HELD_BACK);
        fs::write(&f, "100 memory: too much\n").unwrap();
        note_held_back(&d, Some("memory: still too much"));
        assert_eq!(
            fs::read_to_string(&f).unwrap(),
            "100 memory: still too much\n"
        );
        note_held_back(&d, Some("disk: full"));
        let t = fs::read_to_string(&f).unwrap();
        assert!(
            t.ends_with(" disk: full\n") && !t.starts_with("100 "),
            "{t}"
        );
        note_held_back(&d, None);
        assert!(!f.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn groups() {
        assert_eq!(
            group("runyard-runner@example.paper-2026.3.service"),
            "runyard-runner@example.paper-2026"
        );
        assert_eq!(group("other.service"), "other");
    }

    #[test]
    fn ranking_prefers_repositories_without_a_runner_online() {
        let h = vec![
            ("runyard-runner@o.a.1.service".to_string(), 1.0),
            ("runyard-runner@o.a.2.service".to_string(), 2.0),
        ];
        let w = vec![
            ("runyard-runner@o.a.3.service".to_string(), 3.0),
            ("runyard-runner@o.b.1.service".to_string(), 9.0),
            ("runyard-runner@o.c.1.service".to_string(), 5.0),
        ];
        assert_eq!(
            ranked(&w, &h, None),
            vec![
                "runyard-runner@o.c.1.service",
                "runyard-runner@o.b.1.service",
                "runyard-runner@o.a.3.service"
            ]
        );
        // jobs wait for a: it goes first although it has runners online
        let mut d = BTreeMap::new();
        d.insert(
            "runyard-runner@o.a".to_string(),
            super::super::demand::Need {
                queued: 2,
                oldest: 30,
                other_labels: 0,
                names: vec![],
                jobs: vec![],
            },
        );
        d.insert(
            "runyard-runner@o.b".to_string(),
            super::super::demand::Need::default(),
        );
        assert_eq!(
            ranked(
                &w,
                &h,
                runyard_scheduler::fresh::classify(Some((d, 0)), 0)
                    .fresh()
                    .as_ref()
            ),
            vec![
                "runyard-runner@o.a.3.service",
                "runyard-runner@o.c.1.service",
                "runyard-runner@o.b.1.service"
            ]
        );
    }

    #[test]
    fn only_a_unit_that_loads_as_written_can_be_started() {
        assert!(startable("loaded"));
        // a removed runner: the template makes a unit of its name, with no command to start
        assert!(!startable("bad-setting"));
        assert!(!startable("not-found"));
        assert!(!startable("masked"));
        assert!(!startable("error"));
    }

    #[test]
    fn a_removed_runner_leaves_nothing_in_the_seats() {
        let d = std::env::temp_dir().join(format!("runyard-forget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let (gone, stays) = (
            "runyard-runner@acme.app.2.service",
            "runyard-runner@acme.app.3.service",
        );
        for u in [gone, stays] {
            for prefix in [
                "seat.", "wait.", "grant.", "first.", "env.", "name.", "run.", "queue.",
            ] {
                fs::write(d.join(format!("{prefix}{u}")), "1.0\n").unwrap();
            }
        }
        forget(&d, gone);
        let left: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 8, "{left:?}");
        assert!(left.iter().all(|n| n.ends_with(stays)), "{left:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_seats_of_runners_without_a_record_are_forgotten() {
        let root = std::env::temp_dir().join(format!("runyard-removed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let p = Paths::under(&root);
        let d = root.join("seats");
        fs::create_dir_all(&d).unwrap();
        fs::create_dir_all(&p.records).unwrap();
        fs::write(p.records.join("acme.app.1.unit"), "x\n").unwrap();
        let (kept, gone) = (
            "runyard-runner@acme.app.1.service",
            "runyard-runner@acme.old.1.service",
        );
        for u in [kept, gone] {
            for prefix in ["wait.", "queue.", "name."] {
                fs::write(d.join(format!("{prefix}{u}")), "1.0\n").unwrap();
            }
        }
        fs::write(d.join("observation.json"), "{}").unwrap();
        forget_removed(&d, &p);
        let mut left: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                format!("name.{kept}"),
                "observation.json".to_string(),
                format!("queue.{kept}"),
                format!("wait.{kept}"),
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }
}
