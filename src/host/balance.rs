//! Turns: while runners wait offline for a seat (seats.rs), an online runner that has had no job
//! for a while gives its seat up and queues again, so every repository gets runners online in turn.
//!
//! Seats keep the number of online runners at the limit on concurrent jobs; which runners hold them
//! is decided here. Every POLL seconds: if runners wait and every seat is taken, the online runner
//! that has been idle longest (at least DWELL seconds, and not of the repository first in the
//! queue) is stopped the safe way (drain::stop_idle_single: frozen, checked again, then stopped; a
//! runner handed a job in that moment keeps it) and started again at once, so it waits at the end
//! of the queue. A stop is a normal service stop: the runner ends its session with GitHub and starts
//! a new one when its turn comes; its registration is untouched.
//!
//! When the limit is lowered (`config set max-concurrent-jobs`, or `sync`), more runners hold
//! seats than the limit allows: idle ones give their seats up one by one, longest idle first, and
//! queue again; a runner with a job keeps its seat until the job ends. No job is cut.
//!
//! Nothing is changed while an update or OS maintenance runs. Before 0.8.0 this loop paused idle
//! runners in /var/lib/lab-runner/paused; such runners are started again (they then wait for a
//! seat like the others).

use super::{Out, Paths, demand, drain, seats};
use crate::sys;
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
        || sys::capture(
            "systemctl",
            &["is-active", "-q", "lab-runner-update.service"],
        )
        .ok
        || super::osupdate::rebooting(p)
}

/// Seats apply (pause-when-full on, the default, and a limit on concurrent jobs): the limit.
pub fn enabled(conf: &sys::Conf) -> Option<u32> {
    let on = conf
        .values
        .get("LAB_RUNNER_PAUSE_WHEN_FULL")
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
}

/// Ask GitHub for the demand when it is time (every LAB_RUNNER_DEMAND_POLL s, 15; after the
/// rate limit is used up, after 10 minutes; after another error, after a minute). Not while an
/// update or OS maintenance runs.
pub fn refresh_demand(p: &Paths, t: &mut Turns, out: &mut dyn Out) {
    let now = super::uptime();
    if now < t.next_look || maintenance(p) {
        return;
    }
    let poll = super::secs_or("LAB_RUNNER_DEMAND_POLL", 15.0);
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let served = demand::served(&p.records, &conf);
    let api = demand::Curl {
        dir: demand::tokens_dir(),
    };
    let epoch = demand::now_epoch();
    let group_secs = super::secs_or("LAB_RUNNER_GROUP_POLL", demand::GROUP_SECS as f64) as i64;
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
        super::secs_or("LAB_RUNNER_UNSERVED_POLL", demand::UNSERVED_SECS as f64) as i64;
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
    let dwell = super::secs_or("LAB_RUNNER_SEAT_DWELL", 30.0);
    for (u, _) in &holders {
        if drain::busy_now(u) {
            t.last_busy.insert(u.clone(), now);
        }
    }
    t.last_busy
        .retain(|u, _| holders.iter().any(|(h, _)| h == u));
    // the limit was lowered: idle runners give up seats until the holders fit; a runner with a
    // job keeps its seat until the job ends (it is shed at a later look)
    if holders.len() > limit as usize {
        let mut idle: Vec<(f64, &String)> = holders
            .iter()
            .filter(|(u, _)| states.get(u).map(String::as_str) == Some("active"))
            .filter(|(u, _)| !drain::busy_now(u))
            .map(|(u, claimed)| (t.last_busy.get(u).copied().unwrap_or(0.0).max(*claimed), u))
            .collect();
        idle.sort_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, u)) = idle.first()
            && drain::stop_idle_single(p, u, &mut Quiet)
        {
            seats::release(&d, u);
            let _ = sys::capture("systemctl", &["--no-block", "start", u]);
            out.line(&format!(
                    "{u} gave its seat up: {} runners held seats, the limit is now {limit}; it waits for a free seat",
                holders.len()
            ));
        }
        return;
    }
    let waiters = seats::waiters(&d, &states);
    if waiters.is_empty() || holders.len() < limit as usize {
        return;
    }
    let known = t
        .demand
        .as_ref()
        .and_then(|s| s.fresh(demand::now_epoch()))
        .cloned();
    let busy: BTreeSet<String> = holders
        .iter()
        .filter(|(u, _)| drain::busy_now(u))
        .map(|(u, _)| u.clone())
        .collect();
    let v = View {
        waiters: &waiters,
        holders: &holders,
        states: &states,
        busy: &busy,
        last_busy: &t.last_busy,
        now,
    };
    let pick = match &known {
        Some(need) => by_demand(&v, need),
        None => by_turns(&v, dwell),
    };
    let Some((u, why)) = pick else { return };
    if drain::stop_idle_single(p, &u, &mut Quiet) {
        seats::release(&d, &u);
        let _ = sys::capture("systemctl", &["--no-block", "start", &u]);
        out.line(&format!("{u} {why}; it waits for its next turn"));
    }
}

/// What a decision looks at.
struct View<'a> {
    waiters: &'a [(String, f64)],
    holders: &'a [(String, f64)],
    states: &'a BTreeMap<String, String>,
    busy: &'a BTreeSet<String>,
    last_busy: &'a BTreeMap<String, f64>,
    now: f64,
}

impl View<'_> {
    /// Online runners that are fully started and have no job: (idle since, unit).
    fn idle(&self) -> Vec<(f64, &String)> {
        self.holders
            .iter()
            .filter(|(u, _)| self.states.get(u).map(String::as_str) == Some("active"))
            .filter(|(u, _)| !self.busy.contains(u))
            .map(|(u, claimed)| {
                (
                    self.last_busy.get(u).copied().unwrap_or(0.0).max(*claimed),
                    u,
                )
            })
            .collect()
    }
    fn idle_of(&self, g: &str) -> usize {
        self.idle()
            .iter()
            .filter(|(_, u)| seats::group(u) == g)
            .count()
    }
}

/// Without the demand: the runner idle longest (at least `dwell`) gives its seat to the first
/// waiter of another repository.
fn by_turns(v: &View, dwell: f64) -> Option<(String, String)> {
    let order = seats::ranked(v.waiters, v.holders, None);
    let first = order.first()?;
    let g = seats::group(first);
    let mut idle: Vec<(f64, &String)> = v
        .idle()
        .into_iter()
        .filter(|(_, u)| seats::group(u) != g)
        .filter(|(since, _)| v.now - since >= dwell)
        .collect();
    idle.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (since, u) = idle.first()?;
    Some((
        (*u).clone(),
        format!(
            "had no job for {} s and gave its seat to {first}",
            (v.now - since) as u64
        ),
    ))
}

/// A runner that just came online needs a moment to be handed the job it came for.
const MIN_HOLD: f64 = 10.0;

/// With the demand: a seat moves only to a repository with more jobs queued than idle runners
/// online, from an idle runner whose repository does not need it (nothing queued, or more idle
/// runners than queued jobs). With nothing queued anywhere, seats stay where they are.
fn by_demand(v: &View, need: &BTreeMap<String, demand::Need>) -> Option<(String, String)> {
    let queued = |g: &str| need.get(g).map_or(0, |n| n.queued as usize);
    let order = seats::ranked(v.waiters, v.holders, Some(need));
    let target = order.iter().find(|u| {
        let g = seats::group(u);
        queued(&g) > v.idle_of(&g)
    })?;
    let tg = seats::group(target);
    let mut idle: Vec<(bool, f64, &String)> = v
        .idle()
        .into_iter()
        .filter(|(_, u)| seats::group(u) != tg)
        .filter(|(since, _)| v.now - since >= MIN_HOLD)
        .filter(|(_, u)| {
            let g = seats::group(u);
            v.idle_of(&g) > queued(&g)
        })
        .map(|(since, u)| (queued(&seats::group(u)) > 0, since, u))
        .collect();
    idle.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let (_, _, u) = idle.first()?;
    let n = queued(&tg);
    Some((
        (*u).clone(),
        format!(
            "gave its seat to {target}: {n} job(s) queued for that repository and none waiting for this runner"
        ),
    ))
}

struct Quiet;
impl Out for Quiet {
    fn line(&mut self, _: &str) {}
}

/// lab-runner-balance.service: look every 2 s. On a signal, the paused runners are started
/// before the loop ends (unless an update runs: its restore starts them).
pub fn main(once: bool) -> i32 {
    super::guard_signals();
    let p = Paths::get();
    let poll = super::secs_or("LAB_RUNNER_BALANCE_POLL", 2.0);
    let mut out = super::maint::Prefixed("lab-runner-balance: ");
    let mut turns = Turns::default();
    loop {
        refresh_demand(&p, &mut turns, &mut out);
        step(&p, &mut turns, &mut out);
        if once || !super::nap(poll) {
            break;
        }
    }
    0
}

/// For lab-runner-recover.timer: paused runners while the balancer is not running would stay
/// offline; start them.
pub fn recover(p: &Paths, out: &mut dyn Out) {
    if paused(p).is_empty()
        || sys::capture(
            "systemctl",
            &["is-active", "-q", "lab-runner-balance.service"],
        )
        .ok
    {
        return;
    }
    let Some(_l) = lock(p, false) else { return };
    drain::thaw_single(p, out);
    resume_all(p, "lab-runner-balance.service is not running", out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: &str) -> String {
        format!("actions.runner.lab-{x}.service")
    }

    struct Case {
        waiters: Vec<(String, f64)>,
        holders: Vec<(String, f64)>,
        states: BTreeMap<String, String>,
        busy: BTreeSet<String>,
        last_busy: BTreeMap<String, f64>,
    }

    /// Three repositories, one runner of each online (a-1, b-1, c-1), the others waiting.
    fn case() -> Case {
        let holders = vec![(s("a-1"), 0.0), (s("b-1"), 0.0), (s("c-1"), 0.0)];
        let waiters = vec![(s("a-2"), 1.0), (s("b-2"), 2.0), (s("c-2"), 3.0)];
        let mut states = BTreeMap::new();
        for (u, _) in &holders {
            states.insert(u.clone(), "active".to_string());
        }
        for (u, _) in &waiters {
            states.insert(u.clone(), "activating".to_string());
        }
        Case {
            waiters,
            holders,
            states,
            busy: BTreeSet::new(),
            last_busy: BTreeMap::new(),
        }
    }

    fn need(v: &[(&str, u32)]) -> BTreeMap<String, demand::Need> {
        v.iter()
            .map(|(g, q)| {
                (
                    format!("actions.runner.lab-{g}"),
                    demand::Need {
                        queued: *q,
                        oldest: 5,
                        other_labels: 0,
                    },
                )
            })
            .collect()
    }

    fn pick(c: &Case, n: Option<&BTreeMap<String, demand::Need>>, now: f64) -> Option<String> {
        let v = View {
            waiters: &c.waiters,
            holders: &c.holders,
            states: &c.states,
            busy: &c.busy,
            last_busy: &c.last_busy,
            now,
        };
        match n {
            Some(n) => by_demand(&v, n).map(|x| x.0),
            None => by_turns(&v, 30.0).map(|x| x.0),
        }
    }

    #[test]
    fn nothing_queued_keeps_the_seats() {
        let c = case();
        assert_eq!(pick(&c, Some(&need(&[])), 100.0), None);
        // turns would move one
        assert!(pick(&c, None, 100.0).is_some());
    }

    #[test]
    fn a_busy_repository_gets_a_seat_from_an_idle_one() {
        let mut c = case();
        c.busy.insert(s("a-1"));
        // two jobs wait for a; its runner online is busy
        let n = need(&[("a", 2), ("b", 0), ("c", 0)]);
        let got = pick(&c, Some(&n), 100.0);
        assert!(got == Some(s("b-1")) || got == Some(s("c-1")), "{got:?}");
    }

    #[test]
    fn an_idle_runner_of_the_repository_takes_the_job_itself() {
        let c = case();
        // one job waits for a and a-1 is online and idle: GitHub hands it to a-1
        assert_eq!(pick(&c, Some(&need(&[("a", 1)])), 100.0), None);
    }

    #[test]
    fn a_runner_its_repository_needs_keeps_its_seat() {
        let mut c = case();
        c.busy.insert(s("a-1"));
        // b and c have one job queued each and one idle runner: both are needed
        let n = need(&[("a", 3), ("b", 1), ("c", 1)]);
        assert_eq!(pick(&c, Some(&n), 100.0), None);
    }

    #[test]
    fn a_runner_that_just_came_online_is_left_alone() {
        let mut c = case();
        c.busy.insert(s("a-1"));
        c.holders = vec![(s("a-1"), 0.0), (s("b-1"), 95.0), (s("c-1"), 95.0)];
        let n = need(&[("a", 2)]);
        assert_eq!(pick(&c, Some(&n), 100.0), None);
        assert!(pick(&c, Some(&n), 106.0).is_some());
    }
}
