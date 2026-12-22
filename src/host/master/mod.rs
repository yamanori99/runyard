//! runyard-master: it gives this host's seats to its runners. It is the only process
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
//! Nothing is changed while an update or OS maintenance runs.

pub mod demand;
pub mod drain;
pub mod job_cgroup;
pub mod job_files;
pub mod job_sizes;
pub mod keepalive;
pub mod network;
pub mod not_acquired;
pub mod seats;
pub mod share;
pub mod stuck;

use crate::host::observe::look::{self, Observation};
use crate::host::{Out, Paths};
use crate::sys;
use runyard_scheduler::seats::Look;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

pub fn lock_file(p: &Paths) -> PathBuf {
    p.master_lock.clone()
}

/// Held for each pause or resume, and briefly by a drain before it looks at the runners.
pub struct MasterLock(#[allow(dead_code)] fs::File);

pub fn lock(p: &Paths, wait: bool) -> Option<MasterLock> {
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
    (unsafe { libc::flock(f.as_raw_fd(), mode) } == 0).then_some(MasterLock(f))
}

/// An update, OS maintenance or a drain is in progress (or left its state): hands off.
pub fn maintenance(p: &Paths) -> bool {
    drain::state_present(p)
        || crate::host::update::timers::lock_holder(p).is_some()
        || sys::capture("systemctl", &["is-active", "-q", "runyard-update.service"]).ok
        || crate::host::update::osupdate::rebooting(p)
}

/// Seats apply (a limit on concurrent jobs): the limit. Seats are the only way the limit is kept.
pub fn enabled(conf: &sys::Conf) -> Option<u32> {
    let max = crate::seat_limit::limit(conf).unwrap_or(2);
    (max > 0).then_some(max)
}

/// What the loop remembers between looks: when each online runner was last seen busy, and the
/// demand runyard-scout last wrote (demand.rs; read again at every look).
#[derive(Default)]
pub struct Turns {
    last_busy: BTreeMap<String, f64>,
    demand: Option<demand::State>,
    /// The jobs' memory (M2-M4).
    memory: self::share::Watch,
    /// Why no runner was started for a free seat at the last look, and when that was said: said
    /// again when the kind of reason changes (memory, disk, network), or after 10 minutes.
    held_back: Option<(String, f64)>,
    /// The cgroup directories of the runner units seen running (job_cgroup.rs).
    cgroups: BTreeMap<String, PathBuf>,
    /// CPU admission (runyard_scheduler::cpu).
    cpu: runyard_scheduler::cpu::Gate,
    /// What runyard-observe saw last (observe/look.rs; read again at every look).
    observed: Option<Observation>,
    /// The units seen busy at the last fresh look, to see their jobs end.
    was_busy: BTreeSet<String>,
    /// The units whose job ended, and since when (uptime): what is left in their `job` is ended.
    leftover_since: BTreeMap<String, f64>,
}

/// One look at the host: give a turn to a waiting runner if every seat is taken.
pub fn step(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    let Some(_l) = lock(p, false) else { return };
    if maintenance(p) {
        return;
    }
    drain::thaw_single(p, out);
    drain::thaw_stray(out);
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
            for (u, _) in seats::holders(&d, &states) {
                if public.contains(&seats::group(&u)) {
                    retire_public(p, &d, &u, out);
                }
            }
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
    let mut dwell = crate::host::secs_or("RUNYARD_SEAT_DWELL", 30.0);
    // the rate limit is used up, or GitHub asked for a pause: nothing is known of the queue for a while, and turns are longer
    if t.demand
        .as_ref()
        .is_some_and(|d| d.long_turns(demand::now_epoch()))
    {
        dwell = dwell.max(demand::LIMITED_DWELL as f64);
    }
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
    let known = t.demand.as_ref().and_then(|s| s.fresh(demand::now_epoch()));
    // what runyard-observe saw: a seat is given only on a fresh look
    let seen = t
        .observed
        .clone()
        .and_then(|o| o.fresh(demand::now_epoch()));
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
        stopped |= retire_public(p, &d, u, out);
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
        let tuning = crate::config::tuning(&conf);
        let mut jobs = 0;
        let now = crate::host::uptime();
        if let Some(seen) = &seen {
            for u in online.iter().chain(granted.iter().map(|g| &g.0)) {
                let busy = seen.busy(u);
                jobs += usize::from(busy);
                plan.idle(u, busy);
            }
            // CPU admission: how much the runners' tasks wait for CPU (runyard.slice)
            t.cpu.look(now, seen.cpu, &tuning.cpu);
        }
        plan.forget_others(&online, &granted);
        let mut starting: Vec<(String, u64)> = granted
            .iter()
            .map(|(u, _)| (u.clone(), self::job_sizes::read_queue(u)))
            .collect();
        // M1: a seat is given only if memory for the job it is for can be had; and none while
        // what jobs may reach is not known to hold
        let mut order: Vec<String> = vec![];
        let memory = if free > 0 && !waiters.is_empty() {
            match (self::network::state(), &seen) {
                (self::network::State::Ok, None) => {
                    Err(look::why_not(t.observed.as_ref(), demand::now_epoch()))
                }
                (self::network::State::Ok, Some(seen)) => {
                    let mut said = t.cpu.admit(now, jobs, &tuning.cpu);
                    let ranked = if said.is_ok() {
                        seats::first_ranked(&d, seats::ranked(&waiters, &holders, known.as_ref()))
                    } else {
                        vec![]
                    };
                    for u in ranked.into_iter().take(free) {
                        let next = plan.next(&u);
                        match self::share::admission_for(&conf, seen, &online, &starting, next) {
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
                (self::network::State::Fail(e), _) => Err(format!("network: {e}")),
                (self::network::State::Unknown, _) => Err("network: not checked yet".into()),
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
    // two runners without a job changes what the online runners need by nothing. And an idle
    // runner of a repository with nothing queued gives its seat to one with jobs queued: M1 counts
    // it as a share, which is what keeps the queued job out.
    let decision = if held_back {
        runyard_scheduler::seats::held_back(&look, known.as_ref(), dwell)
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
    ended(t, &online);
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
    fn new(
        p: &Paths,
        conf: &sys::Conf,
        known: Option<&'a runyard_scheduler::fresh::Fresh<BTreeMap<String, demand::Need>>>,
    ) -> Self {
        let known = known.map(|k| &**k);
        let q = match (known, self::share::of_host(conf).budget) {
            (Some(k), Some(budget)) if k.values().any(|n| !n.names.is_empty()) => {
                Some(self::job_sizes::Queue::new(
                    self::job_sizes::load(&p.var_lib),
                    budget,
                    crate::config::tuning(conf),
                    k,
                ))
            }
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

/// The jobs that ended since the last fresh look (runyard-observe saw them busy, and no longer):
/// what they leave in their unit is ended by [`sweep`]. Without a fresh look nothing is taken as
/// ended.
fn ended(t: &mut Turns, online: &[String]) {
    let Some(seen) = t
        .observed
        .clone()
        .and_then(|o| o.fresh(demand::now_epoch()))
    else {
        return;
    };
    let busy: BTreeSet<String> = online.iter().filter(|u| seen.busy(u)).cloned().collect();
    let now = crate::host::uptime();
    for u in t.was_busy.difference(&busy) {
        t.leftover_since.insert(u.clone(), now);
    }
    t.was_busy = busy;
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
    let jobs = self::share::observe(online, crate::config::tuning(conf).memory_stop_pressure);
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
/// online, or done with a job, only seconds ago, or of a repository a job was queued for only
/// seconds ago, while jobs of their repository are queued. Without the demand none is known, and
/// none is kept.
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
            runyard_scheduler::seats::handing(up, idle, need.get(&seats::group(u)))
        })
        .map(|x| x.0)
        .collect()
}

struct Quiet;
impl Out for Quiet {
    fn line(&mut self, _: &str) {}
}

/// runyard-master.service: look every 2 s.
pub fn main(once: bool) -> i32 {
    crate::host::guard_signals();
    let p = Paths::get();
    let poll = crate::host::secs_or("RUNYARD_MASTER_POLL", 2.0);
    let mut out = crate::host::update::timers::Prefixed("runyard-master: ");
    let mut turns = Turns::default();
    crate::host::clerk::job_link::forget_all();
    // Type=notify: systemd counts the service started once this is said, and restarts it when
    // the pings stop (WatchdogSec): a loop stuck anywhere, not only one that ended. Outside
    // systemd (no NOTIFY_SOCKET) these do nothing.
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    // the host first: runyard.slice is limited before any runner is started (and again if the
    // limit was taken away), so that no decision below can take the host's own memory
    let mut guarded_at: Option<f64> = None;
    let mut refused_at: Option<f64> = None;
    loop {
        if guarded_at.is_none_or(|t| crate::host::uptime() - t >= 300.0) {
            // with the host's settings as they are now (memory-reserve, swap-per-job)
            let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
            if let Some(said) = self::share::guard_host(&conf) {
                out.line(&said);
            }
            guarded_at = Some(crate::host::uptime());
        }
        // what runyard-scout found out: a look too old counts as none (State::fresh)
        turns.demand = demand::load(&demand::state_path());
        // what runyard-observe saw: a look too old gives no seat (Observation::fresh)
        turns.observed = look::load(&look::path());
        // a ping after every stage: a missing ping means a stage that hangs
        step(&p, &mut turns, &mut out);
        alive();
        split(&p, &mut turns);
        memory(&p, &mut turns, &mut out);
        if refused_at.is_none_or(|t| crate::host::uptime() - t >= 5.0) {
            crate::host::netns::record_refused();
            // each runner with a seat hears of the stuck jobs of its own repository only
            let holders: Vec<String> = seats::holders(&seats::dir(), &seats::unit_states())
                .into_iter()
                .map(|x| x.0)
                .collect();
            let demand = turns.demand.as_ref();
            job_files::tell_stuck(&holders, &|u| {
                demand.and_then(|s| s.repos.get(&seats::group(u)).cloned())
            });
            refused_at = Some(crate::host::uptime());
        }
        alive();
        if once || !crate::host::nap(poll) {
            break;
        }
    }
    0
}

/// A runner of a repository that is public now, if idle: it goes on standby (no seat, so it does
/// not start again) and root empties its home and work area at once, so that nothing of the
/// repository's private past stays on the host. A runner with a job keeps it (a running job is
/// never cut; the job hook refuses the next). Whether it stopped.
fn retire_public(p: &Paths, d: &std::path::Path, u: &str, out: &mut dyn Out) -> bool {
    if !drain::stop_idle_single(p, u, &mut Quiet) {
        return false;
    }
    seats::release(d, u);
    seats::standby(d, u);
    let key = u
        .strip_prefix(crate::runner_names::UNIT_PREFIX)
        .and_then(|r| r.strip_suffix(".service"))
        .unwrap_or_default();
    let wiped = match crate::host::runner::reset::reset(p, key) {
        Ok(_) => "its home and work area emptied".to_string(),
        Err(e) => format!("its files could not be emptied: {e}"),
    };
    out.line(&format!(
        "{u} goes on standby, {wiped}: its repository is public (runyard sync on your machine removes its runners)"
    ));
    true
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
/// - runyard-scout: without it the demand grows old, and runyard-master falls back to turns. It
///   is started again too.
/// - runyard-observe: without it runyard-master gives no seat. It is started again too.
pub fn revive(p: &Paths, out: &mut dyn Out) {
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    if maintenance(p) {
        return;
    }
    for (unit, needed, why) in [
        (
            "runyard-master.service",
            enabled(&conf).is_some(),
            "runners on standby go online only through it",
        ),
        (
            "runyard-scout.service",
            true,
            "without it runyard-master knows no queued jobs and, after 15 minutes, no network check",
        ),
        (
            "runyard-observe.service",
            true,
            "without it runyard-master gives no seat",
        ),
    ] {
        let installed = sys::capture("systemctl", &["is-enabled", unit]).ok;
        if !installed || !needed || sys::capture("systemctl", &["is-active", "-q", unit]).ok {
            continue;
        }
        let state = sys::capture("systemctl", &["show", "-p", "ActiveState", "--value", unit])
            .stdout
            .trim()
            .to_string();
        let _ = sys::capture("systemctl", &["reset-failed", unit]);
        let started = sys::capture("systemctl", &["--no-block", "start", unit]).ok;
        out.line(&format!(
            "{unit} was not running ({state}); {}: {why}",
            if started {
                "started it"
            } else {
                "could not start it"
            }
        ));
    }
}
