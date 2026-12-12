//! The allocator: it gives this host's seats (job slots) to its runners. It is the only process
//! that waits for seats; a runner without one is on standby, its unit stopped (seats.rs).
//!
//! Every POLL seconds:
//!
//! - A free seat goes to a runner on standby, in the order of runyard_sched::seats::ranked (with
//!   the demand: repositories with jobs queued first). The allocator keeps the seat for it (a
//!   grant) and starts its unit; the unit's ExecCondition takes the seat.
//! - With every seat taken, runyard_sched::seats::decide may move one: from an idle runner to a
//!   runner on standby of a repository that needs it (the demand: queued jobs; without it, what
//!   the host shows: a repository whose runners online are all busy, or one with no runner online
//!   for a while). The idle runner is stopped the safe way (drain::stop_idle_single: frozen,
//!   checked again, then stopped; a runner handed a job in that moment keeps it) and goes on
//!   standby; the seat is granted to the runner the decision names, which is started. A stop is
//!   a normal service stop: the runner ends its session with GitHub and starts a new one when its
//!   turn comes; its registration is untouched.
//! - When the limit is lowered (`config set max-concurrent-jobs`, or `sync`), more runners hold
//!   seats than the limit allows: idle ones give their seats up one by one, longest idle first,
//!   and go on standby; a runner with a job keeps its seat until the job ends. No job is cut.
//!
//! Nothing is changed while an update or OS maintenance runs. Before 0.8.0 this loop paused idle
//! runners in /var/lib/runyard/paused; such runners are started again (they then take a seat or
//! go on standby like the others).

use super::{Out, Paths, demand, drain, seats};
use crate::sys;
use runyard_sched::seats::Look;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

pub fn paused_file(p: &Paths) -> PathBuf {
    p.var_lib.join("paused")
}

pub fn lock_file(p: &Paths) -> PathBuf {
    p.balance_lock.clone()
}

/// The paused units and since when (unix seconds).
pub fn paused(p: &Paths) -> Vec<(String, u64)> {
    fs::read_to_string(paused_file(p))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let u = w.next()?;
            let since = w.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            crate::instance::is_runner_unit(u).then(|| (u.to_string(), since))
        })
        .collect()
}

fn write_paused(p: &Paths, list: &[(String, u64)]) {
    let path = paused_file(p);
    if list.is_empty() {
        let _ = fs::remove_file(&path);
        return;
    }
    let _ = super::mkdir_mode(&p.var_lib, 0o755);
    let body: String = list.iter().map(|(u, t)| format!("{u} {t}\n")).collect();
    let _ = super::write_atomic(&path, body.as_bytes(), 0o644);
}

/// Forget a unit (removed for good, or started by someone else).
pub fn forget(p: &Paths, unit: &str) {
    let list: Vec<_> = paused(p).into_iter().filter(|(u, _)| u != unit).collect();
    write_paused(p, &list);
}

/// Held for each pause or resume, and briefly by a drain before it looks at the runners.
pub struct BalanceLock(#[allow(dead_code)] fs::File);

pub fn lock(p: &Paths, wait: bool) -> Option<BalanceLock> {
    let path = lock_file(p);
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .ok()?;
    let mode = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    // SAFETY: flock on a descriptor we own; released when the file is dropped.
    (unsafe { libc::flock(f.as_raw_fd(), mode) } == 0).then_some(BalanceLock(f))
}

/// An update, OS maintenance or a drain is in progress (or left its state): hands off.
pub fn maintenance(p: &Paths) -> bool {
    drain::state_present(p)
        || super::maint::lock_holder(p).is_some()
        || sys::capture("systemctl", &["is-active", "-q", "runyard-update.service"]).ok
        || super::osupdate::rebooting(p)
}

/// Seats apply (pause-when-full on, the default, and a limit on concurrent jobs): the limit.
pub fn enabled(conf: &sys::Conf) -> Option<u32> {
    let on = conf
        .values
        .get("RUNYARD_PAUSE_WHEN_FULL")
        .is_none_or(|v| v != "off");
    let max = crate::slots::limit(conf).unwrap_or(2);
    (on && max > 0).then_some(max)
}

/// Start the paused runners (those still enabled) and clear the list.
pub fn resume_all(p: &Paths, why: &str, out: &mut dyn Out) {
    let list = paused(p);
    if list.is_empty() {
        return;
    }
    let enabled = drain::units_enabled();
    for (u, _) in &list {
        if enabled.contains(u) {
            let _ = sys::capture("systemctl", &["--no-block", "start", u]);
            out.line(&format!("started {u} again ({why}); it waits for a seat"));
        }
    }
    write_paused(p, &[]);
}

/// What the loop remembers between looks: when each online runner was last seen busy, and the
/// demand (demand.rs) with when to ask GitHub again.
#[derive(Default)]
pub struct Turns {
    last_busy: BTreeMap<String, f64>,
    next_look: f64,
    demand: Option<demand::State>,
    /// The repositories of organizations' runner groups.
    groups: demand::GroupCache,
    /// The jobs' memory (M2-M4).
    memory: super::share::Watch,
    /// Why no runner was started for a free slot at the last look (said once, not every look).
    held_back: Option<String>,
    /// When to try the network access lists again (uptime).
    next_network: f64,
    /// The cgroup directories of the runner units seen running (jobcg.rs).
    cgroups: BTreeMap<String, PathBuf>,
}

/// Ask GitHub for the demand when it is time (every RUNYARD_DEMAND_POLL s, 15; after the
/// rate limit is used up, after 10 minutes; after another error, after a minute). Not while an
/// update or OS maintenance runs.
pub fn refresh_demand(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    let now = super::uptime();
    if now < t.next_look || maintenance(p) {
        return;
    }
    let poll = super::secs_or("RUNYARD_DEMAND_POLL", 15.0);
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let served = demand::served(&p.records, &conf);
    let api = demand::Curl {
        dir: demand::tokens_dir(),
    };
    let epoch = demand::now_epoch();
    let group_secs = super::secs_or("RUNYARD_GROUP_POLL", demand::GROUP_SECS as f64) as i64;
    t.groups
        .0
        .retain(|_, (at, _, _)| epoch - *at < group_secs && epoch >= *at);
    let mut st = demand::look(&api, &served, &mut t.groups, epoch);
    // repositories with queued jobs and no runner here: looked for less often, kept in between
    let prev = t
        .demand
        .clone()
        .or_else(|| demand::load(&demand::state_path()));
    let unserved_every =
        super::secs_or("RUNYARD_UNSERVED_POLL", demand::UNSERVED_SECS as f64) as i64;
    let limited = st
        .fallback
        .as_deref()
        .is_some_and(|f| f.contains("rate limit"));
    match prev {
        Some(p)
            if limited || (epoch - p.unserved_at < unserved_every && epoch >= p.unserved_at) =>
        {
            st.unserved = p.unserved;
            st.unserved_at = p.unserved_at;
            st.unserved_error = p.unserved_error;
        }
        _ => {
            let owners = demand::token_owners(&api.dir);
            let (u, err) = demand::look_unserved(
                &api,
                &owners,
                &demand::served_repos(&served, &t.groups),
                &demand::base_labels(&conf),
                epoch,
            );
            let before: Vec<&String> = t
                .demand
                .as_ref()
                .map(|d| d.unserved.keys().collect())
                .unwrap_or_default();
            for r in u.keys().filter(|r| !before.contains(r)) {
                out.line(&format!(
                    "jobs of {r} wait for runners like these, but it has none here: run `runyard sync` on your machine"
                ));
            }
            st.unserved = u;
            st.unserved_at = epoch;
            st.unserved_error = err;
        }
    }
    t.next_look = now
        + match st.fallback.as_deref() {
            None => demand::interval(poll, demand::repos_asked(&served, &t.groups)),
            Some(f) if f.contains("rate limit") => 600.0,
            Some(_) => poll.max(60.0),
        };
    let before = t.demand.as_ref().and_then(|d| d.fallback.clone());
    if before != st.fallback {
        match &st.fallback {
            Some(f) => out.line(&format!(
                "seats go by turns (an idle runner gives its seat up after 30 s): {f}"
            )),
            None => out.line("seats go to the repositories whose jobs are queued (asked GitHub)"),
        }
    }
    demand::save(&demand::state_path(), &st);
    t.demand = Some(st);
}

/// One look at the host: give a turn to a waiting runner if every seat is taken.
pub fn step(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    let Some(_l) = lock(p, false) else { return };
    if maintenance(p) {
        return;
    }
    drain::thaw_single(p, out);
    drain::thaw_stray(out);
    // runners paused by an earlier version: they queue for a seat like the others
    resume_all(p, "runners are no longer paused; they take turns", out);
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let Some(limit) = enabled(&conf) else { return };
    let d = seats::dir();
    let states = seats::unit_states();
    let holders = seats::holders(&d, &states);
    let now = super::uptime();
    let dwell = super::secs_or("RUNYARD_SEAT_DWELL", 30.0);
    for (u, _) in &holders {
        if drain::busy_now(u) {
            t.last_busy.insert(u.clone(), now);
        }
    }
    t.last_busy
        .retain(|u, _| holders.iter().any(|(h, _)| h == u));
    // when each runner was last online (keepalive.rs)
    let active: Vec<String> = holders
        .iter()
        .filter(|(u, _)| states.get(u).map(String::as_str) == Some("active"))
        .map(|(u, _)| u.clone())
        .collect();
    super::keepalive::mark(
        &super::keepalive::dir(&p.var_lib),
        &active,
        demand::now_epoch(),
    );
    let known = t
        .demand
        .as_ref()
        .and_then(|s| s.fresh(demand::now_epoch()))
        .cloned();
    // free seats (not held, not granted) go to runners on standby; under the seats' lock, so that
    // a runner started by hand meanwhile is counted
    let waiters = {
        let Some(_l) = seats::lock(&d) else { return };
        let holders = seats::holders(&d, &seats::unit_states());
        let granted = seats::grants(&d);
        let waiters: Vec<(String, f64)> = seats::waiters(&d, &states)
            .into_iter()
            .filter(|(u, _)| !granted.iter().any(|(g, _)| g == u))
            .filter(|(u, _)| states.contains_key(u) || seats::exists(&d, u))
            .collect();
        let free = (limit as usize).saturating_sub(holders.len() + granted.len());
        // M1: a slot is free only if memory for a job's share can be had; and none while what
        // jobs may reach is not known to hold
        let online: Vec<String> = holders.iter().map(|x| x.0.clone()).collect();
        let memory = if free > 0 && !waiters.is_empty() {
            match super::network::state() {
                super::network::State::Ok => super::share::admission(&conf, &online),
                super::network::State::Fail(e) => Err(format!("network: {e}")),
                super::network::State::Unknown => Err("network: not checked yet".into()),
            }
        } else {
            Ok(())
        };
        if let Err(why) = &memory {
            if t.held_back.as_ref() != Some(why) {
                out.line(&format!(
                    "a job slot is free but no runner goes online: {why}"
                ));
                t.held_back = Some(why.clone());
            }
            return;
        }
        t.held_back = None;
        if free > 0 && !waiters.is_empty() {
            let order = seats::ranked(&waiters, &holders, known.as_ref());
            for u in order.iter().take(free) {
                seats::grant(&d, u);
                let _ = sys::capture("systemctl", &["--no-block", "start", u]);
                out.line(&format!("{u} takes a free job slot: going online"));
            }
            return;
        }
        if !granted.is_empty() {
            // a runner is being started for a seat: look again once it is online
            return;
        }
        waiters
    };
    let started: BTreeSet<String> = holders
        .iter()
        .filter(|(u, _)| states.get(u).map(String::as_str) == Some("active"))
        .map(|(u, _)| u.clone())
        .collect();
    let busy: BTreeSet<String> = holders
        .iter()
        .filter(|(u, _)| drain::busy_now(u))
        .map(|(u, _)| u.clone())
        .collect();
    let (w, h) = (seats::as_seats(&waiters), seats::as_seats(&holders));
    let names: Vec<String> = waiters.iter().map(|x| x.0.clone()).collect();
    let offline = super::keepalive::offline(
        &super::keepalive::dir(&p.var_lib),
        &names,
        demand::now_epoch(),
    );
    let look = Look {
        waiters: &w,
        holders: &h,
        started: &started,
        busy: &busy,
        last_busy: &t.last_busy,
        now,
        offline: &offline,
    };
    let Some(decision) = runyard_sched::seats::decide(&look, limit as usize, known.as_ref(), dwell)
    else {
        return;
    };
    let u = decision.unit().to_string();
    if drain::stop_idle_single(p, &u, &mut Quiet) {
        seats::release(&d, &u);
        seats::standby(&d, &u);
        if let Some(to) = decision.to() {
            seats::grant(&d, to);
            let _ = sys::capture("systemctl", &["--no-block", "start", to]);
        }
        out.line(&format!("{u} {decision}"));
    }
}

/// Try what jobs may reach after boot and every 10 minutes (subnets change with DHCP and Wi-Fi);
/// runners go online only after a check passed. Not while an update or OS maintenance runs.
fn network(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    let now = super::uptime();
    let before = super::network::state();
    if before == super::network::State::Ok && t.next_network == 0.0 {
        // a check since boot passed (the state is under /run): the next one in its time. One that
        // failed, perhaps by an older release before an update restarted this, is tried again now
        t.next_network = now + super::secs_or("RUNYARD_NETWORK_POLL", 600.0);
        return;
    }
    if (before != super::network::State::Unknown && now < t.next_network) || maintenance(p) {
        return;
    }
    let after = super::network::check(p, out);
    if before != after {
        match &after {
            super::network::State::Ok => {
                out.line("network: jobs reach the internet, not the LAN (checked)")
            }
            super::network::State::Fail(e) => out.line(&format!("network: {e}")),
            super::network::State::Unknown => {}
        }
    }
    // after a failure sooner: a network that comes up late (Wi-Fi) should not keep CI off long
    let wait = match after {
        super::network::State::Ok => super::secs_or("RUNYARD_NETWORK_POLL", 600.0),
        _ => 60.0,
    };
    t.next_network = now + wait;
}

/// Every running runner's job apart from its listener (jobcg.rs), seats or not. Not while an
/// update or OS maintenance runs (a drain freezes and stops units; their cgroups go).
fn split(p: &Paths, t: &mut Turns) {
    if maintenance(p) {
        return;
    }
    let active: Vec<String> = seats::unit_states()
        .into_iter()
        .filter(|(_, st)| st == "active")
        .map(|(u, _)| u)
        .collect();
    t.cgroups.retain(|u, d| active.contains(u) && d.is_dir());
    for u in &active {
        if !t.cgroups.contains_key(u)
            && let Some(d) = super::share::unit_cgroup(u)
        {
            t.cgroups.insert(u.clone(), d);
        }
        if let Some(d) = t.cgroups.get(u) {
            super::jobcg::place_at(u, d);
        }
    }
}

/// M2-M4 for the online runners. Not while an update or OS maintenance runs.
fn memory(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    if maintenance(p) {
        return;
    }
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let online: Vec<String> = seats::holders(&seats::dir(), &seats::unit_states())
        .into_iter()
        .map(|x| x.0)
        .collect();
    super::share::tick(&conf, &online, &mut t.memory, out);
}

struct Quiet;
impl Out for Quiet {
    fn line(&mut self, _: &str) {}
}

/// runyard-balance.service: look every 2 s. On a signal, the paused runners are started
/// before the loop ends (unless an update runs: its restore starts them).
pub fn main(once: bool) -> i32 {
    super::guard_signals();
    let p = Paths::get();
    let poll = super::secs_or("RUNYARD_BALANCE_POLL", 2.0);
    let mut out = super::maint::Prefixed("runyard-balance: ");
    let mut turns = Turns::default();
    loop {
        network(&p, &mut turns, &mut out);
        refresh_demand(&p, &mut turns, &mut out);
        step(&p, &mut turns, &mut out);
        split(&p, &mut turns);
        memory(&p, &mut turns, &mut out);
        if once || !super::nap(poll) {
            break;
        }
    }
    0
}

/// For runyard-recover.timer (every 2 minutes, not during an update or OS maintenance):
///
/// - The allocator is the only one that starts runners on standby. If it is not running (it
///   failed past its restarts, or was stopped and the host is not in maintenance), runners on
///   standby would stay offline: it is started again, and the journal says so.
/// - Paused runners of before 0.8.0 while it is not running would stay offline: start them.
pub fn recover(p: &Paths, out: &mut dyn Out) {
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let installed = sys::capture("systemctl", &["is-enabled", "runyard-balance.service"]).ok;
    if installed
        && enabled(&conf).is_some()
        && !maintenance(p)
        && !sys::capture("systemctl", &["is-active", "-q", "runyard-balance.service"]).ok
    {
        let state = sys::capture(
            "systemctl",
            &[
                "show",
                "-p",
                "ActiveState",
                "--value",
                "runyard-balance.service",
            ],
        )
        .stdout
        .trim()
        .to_string();
        let _ = sys::capture("systemctl", &["reset-failed", "runyard-balance.service"]);
        let started = sys::capture(
            "systemctl",
            &["--no-block", "start", "runyard-balance.service"],
        )
        .ok;
        out.line(&format!(
            "runyard-balance.service was not running ({state}); {}: runners on standby go online only through it",
            if started { "started it" } else { "could not start it" }
        ));
    }
    if paused(p).is_empty()
        || sys::capture("systemctl", &["is-active", "-q", "runyard-balance.service"]).ok
    {
        return;
    }
    let Some(_l) = lock(p, false) else { return };
    drain::thaw_single(p, out);
    resume_all(p, "runyard-balance.service is not running", out);
}
