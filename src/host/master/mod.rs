//! runyard-master: it gives this host's seats (job slots) to its runners. It is the only process
//! that waits for seats; a runner without one is on standby, its unit stopped (seats.rs).
//!
//! Every POLL seconds:
//!
//! - A free seat goes to a runner on standby, in the order of runyard_scheduler::seats::ranked (with
//!   the demand: repositories with jobs queued first). runyard-master keeps the seat for it (a
//!   grant) and starts its unit; the unit's ExecCondition takes the seat.
//! - With every seat taken, runyard_scheduler::seats::decide may move one: from an idle runner to a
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

pub mod demand;
pub mod drain;
pub mod job_cgroup;
pub mod job_sizes;
pub mod keepalive;
pub mod network;
pub mod seats;
pub mod share;

use crate::host::{Out, Paths};
use crate::sys;
use runyard_scheduler::seats::Look;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

pub fn paused_file(p: &Paths) -> PathBuf {
    p.var_lib.join("paused")
}

pub fn lock_file(p: &Paths) -> PathBuf {
    p.master_lock.clone()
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
    let _ = crate::host::mkdir_mode(&p.var_lib, 0o755);
    let body: String = list.iter().map(|(u, t)| format!("{u} {t}\n")).collect();
    let _ = crate::host::write_atomic(&path, body.as_bytes(), 0o644);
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
        || crate::host::update::timers::lock_holder(p).is_some()
        || sys::capture("systemctl", &["is-active", "-q", "runyard-update.service"]).ok
        || crate::host::update::osupdate::rebooting(p)
}

/// Seats apply (a limit on concurrent jobs): the limit. Seats are the only way the limit is kept
/// (0.19); before, job slots (flock, hooks) kept it too, and pause-when-full off left them alone.
pub fn enabled(conf: &sys::Conf) -> Option<u32> {
    let max = crate::seat_limit::limit(conf).unwrap_or(2);
    (max > 0).then_some(max)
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
    memory: self::share::Watch,
    /// Why no runner was started for a free seat at the last look, and when that was said: said
    /// again when the kind of reason changes (memory, disk, network), or after 10 minutes.
    held_back: Option<(String, f64)>,
    /// When to try the network access lists again (uptime).
    next_network: f64,
    /// The cgroup directories of the runner units seen running (job_cgroup.rs).
    cgroups: BTreeMap<String, PathBuf>,
    /// CPU admission (runyard_scheduler::cpu).
    cpu: runyard_scheduler::cpu::Gate,
    /// The jobs running now, to learn how heavy they are (job_sizes.rs).
    running: BTreeMap<String, self::job_sizes::Running>,
    /// The units whose job ended, and since when (uptime): what is left in their `job` is ended.
    leftover_since: BTreeMap<String, f64>,
    /// The running jobs not yet confirmed on GitHub (job_link.rs): when to ask again, how often
    /// asked.
    unconfirmed: BTreeMap<String, (f64, u32)>,
    /// Queued jobs already named in the journal as waiting too long (their URLs).
    stuck_said: BTreeSet<String>,
}

/// A queued job that has waited this long while a runner of its repository is online here is
/// named in the journal (seconds).
const STUCK_SECS: u64 = 600;

/// Name in the journal, once each, the queued jobs that wait too long: with a runner of their
/// repository online and idle here (GitHub handed the job to another runner, one that is gone or
/// offline, and waits for it), or with none online (and why not).
fn stuck_jobs(t: &mut Turns, out: &mut dyn Out) {
    let Some(st) = t.demand.as_ref().filter(|s| s.fallback.is_none()) else {
        return;
    };
    let d = seats::dir();
    let states = seats::unit_states();
    let holders = seats::holders(&d, &states);
    let held_back = fs::read_to_string(d.join("held-back")).unwrap_or_default();
    let mut queued_now = BTreeSet::new();
    for (group, need) in &st.groups {
        let repo = st
            .repos
            .get(group)
            .cloned()
            .unwrap_or_else(|| group.clone());
        let online: Vec<&String> = holders
            .iter()
            .map(|(u, _)| u)
            .filter(|u| seats::group(u) == *group)
            .collect();
        for j in &need.jobs {
            queued_now.insert(j.url.clone());
            if j.waited < STUCK_SECS || t.stuck_said.contains(&j.url) {
                continue;
            }
            let idle: Vec<&&String> = online.iter().filter(|u| !drain::busy_now(u)).collect();
            let m = j.waited / 60;
            out.line(&match (idle.first(), online.is_empty()) {
                (Some(u), _) => format!(
                    "{repo}: job {} has waited {m} min while {u} is online and idle: GitHub handed it to a runner that went offline or ended, and waits for that one",
                    j.url
                ),
                (None, true) => format!(
                    "{repo}: job {} has waited {m} min with no runner of it online here: {}",
                    j.url,
                    held_back.split_once(' ').map(|x| x.1.trim()).filter(|w| !w.is_empty()).unwrap_or("its runners wait for a seat")
                ),
                (None, false) => format!(
                    "{repo}: job {} has waited {m} min; the runners of it here are busy",
                    j.url
                ),
            });
            t.stuck_said.insert(j.url.clone());
        }
    }
    t.stuck_said.retain(|u| queued_now.contains(u));
}

/// Ask GitHub for the demand when it is time (every RUNYARD_DEMAND_POLL s, 15; after the
/// rate limit is used up, after 10 minutes; after another error, after a minute). Not while an
/// update or OS maintenance runs.
pub fn refresh_demand(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    let now = crate::host::uptime();
    // also during an update: only a read, and status should not show a stale queue
    if now < t.next_look {
        return;
    }
    let poll = crate::host::secs_or("RUNYARD_DEMAND_POLL", 15.0);
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let served = demand::served(&p.records, &conf);
    let api = demand::Curl {
        dir: demand::tokens_dir(),
        // a look at GitHub holds up the seats; it is cut at a minute (the watchdog)
        until: Some(std::time::Instant::now() + std::time::Duration::from_secs(50)),
    };
    let epoch = demand::now_epoch();
    let group_secs = crate::host::secs_or("RUNYARD_GROUP_POLL", demand::GROUP_SECS as f64) as i64;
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
        crate::host::secs_or("RUNYARD_UNSERVED_POLL", demand::UNSERVED_SECS as f64) as i64;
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
    // repositories made public after their runners were registered: no seat for them
    let prev_public = t.demand.as_ref().map(|d| (d.public.clone(), d.public_at));
    match prev_public {
        Some((p, at)) if limited || (epoch - at < demand::PUBLIC_SECS && epoch >= at) => {
            st.public = p;
            st.public_at = at;
        }
        before => {
            let before = before.map(|b| b.0).unwrap_or_default();
            st.public = demand::look_public(&api, &served, &before);
            st.public_at = epoch;
            for r in st
                .public
                .values()
                .filter(|r| !before.values().any(|b| b == *r))
            {
                out.line(&format!(
                    "{r} is public: its runners get no seat. Run `runyard sync` on your machine to remove them"
                ));
            }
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
    stuck_jobs(t, out);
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
    let d = seats::dir();
    let Some(limit) = enabled(&conf) else {
        // No limit: every runner on standby goes online again (it was kept back by an update or
        // OS maintenance, or by a network check that had not passed yet).
        let states = seats::unit_states();
        let public: BTreeSet<String> = t
            .demand
            .as_ref()
            .map(|s| s.public.keys().cloned().collect())
            .unwrap_or_default();
        if self::network::state() == self::network::State::Ok {
            for (u, _) in seats::waiters(&d, &states) {
                if public.contains(&seats::group(&u)) {
                    continue;
                }
                if states.contains_key(&u) || seats::exists(&d, &u) {
                    let _ = sys::capture("systemctl", &["--no-block", "start", &u]);
                    out.line(&format!(
                        "{u} goes online again (no limit on concurrent jobs)"
                    ));
                }
            }
        }
        return;
    };
    let states = seats::unit_states();
    let holders = seats::holders(&d, &states);
    let now = crate::host::uptime();
    let dwell = crate::host::secs_or("RUNYARD_SEAT_DWELL", 30.0);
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
    self::keepalive::mark(
        &self::keepalive::dir(&p.var_lib),
        &active,
        demand::now_epoch(),
    );
    let known = t
        .demand
        .as_ref()
        .and_then(|s| s.fresh(demand::now_epoch()))
        .cloned();
    // runners of a repository that is public now: an idle one goes on standby, none goes online
    let public: BTreeSet<String> = t
        .demand
        .as_ref()
        .map(|s| s.public.keys().cloned().collect())
        .unwrap_or_default();
    let mut stopped = false;
    for (u, _) in holders
        .iter()
        .filter(|(u, _)| public.contains(&seats::group(u)))
    {
        if drain::stop_idle_single(p, u, &mut Quiet) {
            seats::release(&d, u);
            seats::standby(&d, u);
            out.line(&format!("{u} goes on standby: its repository is public"));
            stopped = true;
        }
    }
    if stopped {
        // look again with what is online now
        return;
    }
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
            .filter(|(u, _)| !public.contains(&seats::group(u)))
            .collect();
        let free = (limit as usize).saturating_sub(holders.len() + granted.len());
        let online: Vec<String> = holders.iter().map(|x| x.0.clone()).collect();
        // method E: each idle runner, and each runner given a seat, is counted as the queued
        // job it may take next, the heaviest of its repository first (job_sizes.rs)
        let mut plan = QueuePlan::new(p, &conf, known.as_ref());
        let mut jobs = 0;
        for u in online.iter().chain(granted.iter().map(|g| &g.0)) {
            let busy = self::share::unit_cgroup(u).is_some_and(|d| self::share::busy(&d));
            jobs += usize::from(busy);
            plan.idle(u, busy);
        }
        // CPU admission: how much the runners' tasks wait for CPU (runyard.slice)
        let now = crate::host::uptime();
        t.cpu.look(now, self::share::cpu_pressure());
        plan.forget_others(&online, &granted);
        let mut starting: Vec<(String, u64)> = granted
            .iter()
            .map(|(u, _)| (u.clone(), self::job_sizes::read_queue(u)))
            .collect();
        // M1: a seat is given only if memory for the job it is for can be had; and none while
        // what jobs may reach is not known to hold
        let mut order: Vec<String> = vec![];
        let memory = if free > 0 && !waiters.is_empty() {
            match self::network::state() {
                self::network::State::Ok => {
                    let mut said = t.cpu.admit(now, jobs);
                    let ranked = if said.is_ok() {
                        seats::first_ranked(&d, seats::ranked(&waiters, &holders, known.as_ref()))
                    } else {
                        vec![]
                    };
                    for u in ranked.into_iter().take(free) {
                        let next = plan.next(&u);
                        match self::share::admission_for(&conf, &online, &starting, next) {
                            Ok(()) => {
                                plan.take(&u);
                                starting.push((u.clone(), next));
                                order.push(u);
                            }
                            Err(e) => {
                                said = Err(e);
                                break;
                            }
                        }
                    }
                    if order.is_empty() { said } else { Ok(()) }
                }
                self::network::State::Fail(e) => Err(format!("network: {e}")),
                self::network::State::Unknown => Err("network: not checked yet".into()),
            }
        } else {
            Ok(())
        };
        if let Err(why) = &memory {
            let kind = why.split(':').next().unwrap_or_default().to_string();
            let now = crate::host::uptime();
            let said = t
                .held_back
                .as_ref()
                .is_some_and(|(k, at)| *k == kind && now - at < 600.0);
            if !said {
                out.line(&format!("a seat is free but no runner goes online: {why}"));
                t.held_back = Some((kind, now));
            }
            seats::note_held_back(&d, Some(why));
        } else {
            t.held_back = None;
            seats::note_held_back(&d, None);
        }
        if !order.is_empty() {
            for u in &order {
                seats::grant(&d, u);
                let _ = sys::capture("systemctl", &["--no-block", "start", u]);
                out.line(&format!("{u} takes a free seat: going online"));
            }
            return;
        }
        if !granted.is_empty() {
            // a runner is being started for a seat: look again once it is online
            return;
        }
        (waiters, memory.is_err())
    };
    let (waiters, held_back) = waiters;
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
    let offline = self::keepalive::offline(
        &self::keepalive::dir(&p.var_lib),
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
    // While free seats stay empty (memory, disk or network say no), a runner on standby for 7 days
    // still gets an idle runner's seat for a while, so that GitHub does not remove it: a swap of
    // two runners without a job changes what the online runners need by nothing.
    let decision = if held_back {
        runyard_scheduler::seats::keepalive(&look, known.as_ref(), dwell)
    } else {
        runyard_scheduler::seats::decide(&look, limit as usize, known.as_ref(), dwell)
    };
    let Some(decision) = decision else {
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
    let now = crate::host::uptime();
    let before = self::network::state();
    if before == self::network::State::Ok && t.next_network == 0.0 {
        // a check since boot passed (the state is under /run): the next one in its time. One that
        // failed, perhaps by an older release before an update restarted this, is tried again now
        t.next_network = now + crate::host::secs_or("RUNYARD_NETWORK_POLL", 600.0);
        return;
    }
    if (before != self::network::State::Unknown && now < t.next_network) || maintenance(p) {
        return;
    }
    let after = self::network::check(p, out);
    if before != after {
        match &after {
            self::network::State::Ok => {
                out.line("network: jobs reach the internet, not the LAN (checked)")
            }
            self::network::State::Fail(e) => out.line(&format!("network: {e}")),
            self::network::State::Unknown => {}
        }
    }
    // after a failure sooner: a network that comes up late (Wi-Fi) should not keep CI off long
    let wait = match after {
        self::network::State::Ok => crate::host::secs_or("RUNYARD_NETWORK_POLL", 600.0),
        _ => 60.0,
    };
    t.next_network = now + wait;
}

/// Every running runner's job apart from its listener (job_cgroup.rs), seats or not. Also during an
/// update or OS maintenance: the jobs a drain waits for still run (a unit it stopped is no longer
/// active and is left alone).
fn split(_p: &Paths, t: &mut Turns) {
    let active: Vec<String> = seats::unit_states()
        .into_iter()
        .filter(|(_, st)| st == "active")
        .map(|(u, _)| u)
        .collect();
    t.cgroups.retain(|u, d| active.contains(u) && d.is_dir());
    for u in &active {
        if !t.cgroups.contains_key(u)
            && let Some(d) = self::share::unit_cgroup(u)
        {
            t.cgroups.insert(u.clone(), d);
        }
        if let Some(d) = t.cgroups.get(u) {
            self::job_cgroup::place_at(u, d);
        }
    }
}

/// M2-M4 for the online runners, also while an update or OS maintenance drains them: the jobs it
/// waits for still run and still share memory (before 0.19.3 a drain left their memory.high where
/// it was, and a job slowed beside others stayed slowed after they ended). Only giving seats up
/// (shed) is left to the drain then.
fn memory(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let online: Vec<String> = seats::holders(&seats::dir(), &seats::unit_states())
        .into_iter()
        .map(|x| x.0)
        .collect();
    learn(p, t, &online, self::share::of_host(&conf).budget, out);
    sweep(t, &online, out);
    if !maintenance(p) {
        shed(p, t, &conf, &online, out);
    }
    self::share::tick(&conf, &online, &mut t.memory, out);
}

/// Method E for one look ([`self::job_sizes::Queue`]), and what each runner stands for written
/// where M1 and the seats given up read it ([`self::job_sizes::queue_file`]).
struct QueuePlan<'a> {
    q: Option<self::job_sizes::Queue<'a>>,
}

impl<'a> QueuePlan<'a> {
    fn new(p: &Paths, conf: &sys::Conf, known: Option<&'a BTreeMap<String, demand::Need>>) -> Self {
        let q = match (known, self::share::of_host(conf).budget) {
            (Some(k), Some(budget)) if k.values().any(|n| !n.names.is_empty()) => Some(
                self::job_sizes::Queue::new(self::job_sizes::load(&p.var_lib), budget, k),
            ),
            _ => None,
        };
        QueuePlan { q }
    }

    /// What the next runner of `unit`'s group is counted as (0: nothing known).
    fn next(&mut self, unit: &str) -> u64 {
        self.q.as_mut().map_or(0, |q| q.next(unit))
    }

    /// `unit` stands for the next queued job of its group.
    fn take(&mut self, unit: &str) -> u64 {
        let w = self.q.as_mut().map_or(0, |q| q.take(unit));
        let f = self::job_sizes::queue_file(unit);
        if w > 0 {
            let _ = fs::write(f, w.to_string());
        } else {
            let _ = fs::remove_file(f);
        }
        w
    }

    /// An online runner (or one given a seat): idle, it stands for the next queued job of its
    /// group; with a job, for none.
    fn idle(&mut self, unit: &str, busy: bool) {
        if busy {
            let _ = fs::remove_file(self::job_sizes::queue_file(unit));
        } else {
            self.take(unit);
        }
    }

    /// Runners neither online nor given a seat stand for nothing.
    fn forget_others(&self, online: &[String], granted: &[(String, f64)]) {
        let Ok(rd) = fs::read_dir(seats::dir()) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(u) = name.strip_prefix("queue.")
                && !online.iter().any(|o| o == u)
                && !granted.iter().any(|g| g.0 == u)
            {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// How heavy each job is (job_sizes.rs): a job that starts gets what it is known to need written
/// down for M1; while it runs its unit's most is kept; when it ends that is recorded.
fn learn(p: &Paths, t: &mut Turns, online: &[String], budget: Option<u64>, out: &mut dyn Out) {
    use self::job_sizes;
    let mut book: Option<job_sizes::Book> = None;
    let mut changed = false;
    for u in online {
        let Some(d) = self::share::unit_cgroup(u) else {
            continue;
        };
        let busy = self::share::busy(&d);
        let current = self::share::working_set(&d).unwrap_or(0);
        if busy {
            let r = t.running.entry(u.clone()).or_insert_with(|| {
                let key = job_sizes::running_job(u).map(|j| job_sizes::key(u, &j));
                let b = book.get_or_insert_with(|| job_sizes::load(&p.var_lib));
                // what it is counted to need until it shows its size: its record, the same job
                // under another name, its repository's most, or half the budget (job_sizes.rs)
                let (need, from) = match (key.as_deref(), budget) {
                    (Some(k), Some(bu)) => {
                        let (n, s) = job_sizes::estimate(b, k, bu);
                        (n, Some(s))
                    }
                    (Some(k), None) => (job_sizes::expected(b, k), None),
                    // the job's name could not be read: its repository's most, or half
                    (None, Some(bu)) => {
                        let (n, s) = job_sizes::estimate(b, &job_sizes::key(u, ""), bu);
                        (n, Some(s))
                    }
                    (None, None) => (0, None),
                };
                if need > 0 {
                    let _ = fs::write(job_sizes::expect_file(u), need.to_string());
                    out.line(&format!(
                        "{u}: {} is counted as {:.1} GiB ({}); that room is kept for it",
                        key.as_deref()
                            .and_then(|k| k.split_once('\t'))
                            .map_or("its job", |x| x.1),
                        need as f64 / self::share::GIB as f64,
                        from.map_or("its record".to_string(), |s| s.describe())
                    ));
                }
                job_sizes::Running {
                    key,
                    peak: 0,
                    series: crate::host::observe::series::Series::new(crate::host::uptime()),
                }
            });
            r.peak = r.peak.max(current);
            let now = crate::host::uptime();
            if r.series.due(now)
                && let Some(l) = crate::host::observe::series::look(&d)
            {
                r.series.add(now, l);
            }
            identify(t, u, out);
        }
    }
    let ended: Vec<String> = t
        .running
        .keys()
        .filter(|u| {
            !online.contains(u)
                || self::share::unit_cgroup(u).is_none_or(|d| !self::share::busy(&d))
        })
        .cloned()
        .collect();
    for u in ended {
        let _ = fs::remove_file(job_sizes::expect_file(&u));
        crate::host::clerk::job_link::forget(&u);
        t.unconfirmed.remove(&u);
        t.leftover_since.insert(u.clone(), crate::host::uptime());
        if let Some(r) = t.running.remove(&u)
            && let Some(k) = r.key
            && r.peak > 0
        {
            if let Err(e) =
                crate::host::observe::series::keep(&p.var_lib, &k, demand::now_epoch(), &r.series)
            {
                out.line(&format!("{u}: its job's series could not be kept: {e}"));
            }
            let b = book.get_or_insert_with(|| job_sizes::load(&p.var_lib));
            job_sizes::record(b, &k, r.peak, demand::now_epoch().max(0) as u64);
            changed = true;
            out.line(&format!(
                "{u}: {} used up to {:.1} GiB; kept for its next runs",
                k.split_once('\t').map_or(k.as_str(), |x| x.1),
                r.peak as f64 / self::share::GIB as f64
            ));
        }
    }
    if changed && let Some(b) = &book {
        job_sizes::save(&p.var_lib, b);
    }
}

/// Find which GitHub job `u` runs (job_link.rs), for status and the journal: the run as soon as the
/// job-started hook noted it, the job once GitHub confirms it. Asked again every 30 s, at most 10
/// times; a job that stays unconfirmed is shown with its run's address.
fn identify(t: &mut Turns, u: &str, out: &mut dyn Out) {
    use crate::host::clerk::job_link::{self, Found};
    if !t.unconfirmed.contains_key(u) && job_link::load(u).is_some() {
        return;
    }
    let now = crate::host::uptime();
    let (next, tries) = t.unconfirmed.get(u).copied().unwrap_or((now, 0));
    if now < next || tries >= 10 {
        return;
    }
    let api = demand::Curl {
        dir: demand::tokens_dir(),
        // one request (10 s at most), well within the watchdog
        until: Some(std::time::Instant::now() + std::time::Duration::from_secs(10)),
    };
    let name = self::job_sizes::running_job(u);
    match job_link::resolve(u, &api, &crate::host::hostname(), name) {
        Found::Job(j) => {
            t.unconfirmed.remove(u);
            out.line(&format!(
                "{u}: runs \"{}\": {}",
                j.name.as_deref().unwrap_or("?"),
                j.url()
            ));
            job_link::save(u, &j);
        }
        Found::Run(j, why) => {
            if tries == 0 {
                out.line(&format!(
                    "{u}: runs a job of {}; which job is not confirmed yet ({why})",
                    j.run_url()
                ));
            }
            job_link::save(u, &j);
            t.unconfirmed.insert(u.to_string(), (now + 30.0, tries + 1));
        }
        // the hook may not have run yet: soon again
        Found::NoHint => {
            t.unconfirmed.insert(u.to_string(), (now + 5.0, tries + 1));
        }
    }
}

/// What a finished job left in its unit (processes in `job` that the listener did not start,
/// 10 s after its Runner.Worker ended, while no other job runs there) is ended, and the journal
/// says what it was. Only after a job runyard-master saw end.
fn sweep(t: &mut Turns, online: &[String], out: &mut dyn Out) {
    let now = crate::host::uptime();
    t.leftover_since.retain(|u, _| online.contains(u));
    let watched: Vec<(String, f64)> = t
        .leftover_since
        .iter()
        .map(|(u, s)| (u.clone(), *s))
        .collect();
    for (u, since) in watched {
        let u = &u;
        let left = self::job_cgroup::leftovers(u);
        if left.is_empty() {
            if now - since >= crate::host::secs_or("RUNYARD_LEFTOVER_GRACE", 10.0) {
                t.leftover_since.remove(u);
            }
            continue;
        }
        if now - since < crate::host::secs_or("RUNYARD_LEFTOVER_GRACE", 10.0) {
            continue;
        }
        let n = self::job_cgroup::end_leftovers(&left);
        if n > 0 {
            let names: Vec<&str> = left.iter().map(|x| x.1.as_str()).collect();
            out.line(&format!(
                "{u}: ended {n} process(es) its last job left behind: {}",
                names.join(", ")
            ));
        }
        t.leftover_since.remove(u);
    }
}

/// M1 after the fact: when a job grows (or is known to grow) beyond what the online runners
/// leave it, an idle runner gives its seat up, so that no job is slowed or stopped for a job
/// that has not started. A runner with a job never does.
fn shed(p: &Paths, t: &Turns, conf: &sys::Conf, online: &[String], out: &mut dyn Out) {
    let s = self::share::of_host(conf);
    let (Some(share), Some(budget)) = (s.memory, s.budget) else {
        return;
    };
    let jobs = self::share::observe(online);
    let handing = handing(t);
    let Some(j) = runyard_scheduler::memory::shed(budget, &jobs, share, &handing) else {
        return;
    };
    let u = j.unit.clone();
    let Some(_l) = lock(p, false) else { return };
    let d = seats::dir();
    if drain::stop_idle_single(p, &u, &mut Quiet) {
        seats::release(&d, &u);
        seats::standby(&d, &u);
        out.line(&format!(
            "{u} gave its seat up while idle: the jobs that run are known to need the memory of its seat; it goes online again when they end"
        ));
    }
}

/// The idle runners GitHub may be handing a queued job to (runyard_scheduler::seats::HANDOFF):
/// online, or done with a job, only seconds ago, while jobs of their repository are queued.
/// Without the demand none is known, and none is kept.
fn handing(t: &Turns) -> BTreeSet<String> {
    let now = demand::now_epoch();
    let Some(need) = t.demand.as_ref().and_then(|d| d.fresh(now)) else {
        return BTreeSet::new();
    };
    let up = crate::host::uptime();
    seats::holders(&seats::dir(), &seats::unit_states())
        .into_iter()
        .filter(|(u, since)| {
            let idle = t.last_busy.get(u).copied().unwrap_or(0.0).max(*since);
            let queued = need.get(&seats::group(u)).map_or(0, |n| n.queued);
            runyard_scheduler::seats::handing(up, idle, queued)
        })
        .map(|x| x.0)
        .collect()
}

struct Quiet;
impl Out for Quiet {
    fn line(&mut self, _: &str) {}
}

/// runyard-master.service: look every 2 s. On a signal, the paused runners are started
/// before the loop ends (unless an update runs: its restore starts them).
pub fn main(once: bool) -> i32 {
    crate::host::guard_signals();
    let p = Paths::get();
    let poll = crate::host::secs_or("RUNYARD_MASTER_POLL", 2.0);
    let mut out = crate::host::update::timers::Prefixed("runyard-master: ");
    let mut turns = Turns::default();
    crate::host::clerk::job_link::forget_all();
    demand::mark_started(&demand::started_path(), demand::now_epoch());
    // Type=notify: systemd counts the service started once this is said, and restarts it when
    // the pings stop (WatchdogSec): a loop stuck anywhere, not only one that ended. Outside
    // systemd (no NOTIFY_SOCKET) these do nothing.
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    // the host first: runyard.slice is limited before any runner is started (and again if the
    // limit was taken away), so that no decision below can take the host's own memory
    let mut guarded_at: Option<f64> = None;
    loop {
        if guarded_at.is_none_or(|t| crate::host::uptime() - t >= 300.0) {
            if let Some(said) = self::share::guard_host() {
                out.line(&said);
            }
            guarded_at = Some(crate::host::uptime());
        }
        // a ping after every stage: each is bounded (the network check, GitHub) well below
        // WatchdogSec, so a missing ping means a stage that hangs
        network(&p, &mut turns, &mut out);
        alive();
        refresh_demand(&p, &mut turns, &mut out);
        alive();
        step(&p, &mut turns, &mut out);
        alive();
        split(&p, &mut turns);
        memory(&p, &mut turns, &mut out);
        alive();
        if once || !crate::host::nap(poll) {
            break;
        }
    }
    0
}

/// Tell systemd's watchdog that the loop goes on.
fn alive() {
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
}

/// For runyard-wreck.timer (every 2 minutes, not during an update or OS maintenance):
///
/// - runyard-master is the only one that starts runners on standby. If it is not running (it
///   failed past its restarts, or was stopped and the host is not in maintenance), runners on
///   standby would stay offline: it is started again, and the journal says so.
/// - Paused runners of before 0.8.0 while it is not running would stay offline: start them.
pub fn revive(p: &Paths, out: &mut dyn Out) {
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let installed = sys::capture("systemctl", &["is-enabled", "runyard-master.service"]).ok;
    if installed
        && enabled(&conf).is_some()
        && !maintenance(p)
        && !sys::capture("systemctl", &["is-active", "-q", "runyard-master.service"]).ok
    {
        let state = sys::capture(
            "systemctl",
            &[
                "show",
                "-p",
                "ActiveState",
                "--value",
                "runyard-master.service",
            ],
        )
        .stdout
        .trim()
        .to_string();
        let _ = sys::capture("systemctl", &["reset-failed", "runyard-master.service"]);
        let started = sys::capture(
            "systemctl",
            &["--no-block", "start", "runyard-master.service"],
        )
        .ok;
        out.line(&format!(
            "runyard-master.service was not running ({state}); {}: runners on standby go online only through it",
            if started { "started it" } else { "could not start it" }
        ));
    }
    if paused(p).is_empty()
        || sys::capture("systemctl", &["is-active", "-q", "runyard-master.service"]).ok
    {
        return;
    }
    let Some(_l) = lock(p, false) else { return };
    drain::thaw_single(p, out);
    resume_all(p, "runyard-master.service is not running", out);
}
