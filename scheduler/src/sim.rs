//! A simulator of one host: repositories send jobs, GitHub hands them to idle online runners,
//! and the scheduler's decisions ([`crate::seats`]) move the seats. Time goes in steps of one
//! second; everything is deterministic for a given seed.
//!
//! It is a model, not the host: a runner takes `startup` seconds from its seat to online (the
//! listener's sign-in), GitHub hands a queued job to an idle online runner of its repository at
//! the next step, and the demand is what GitHub would have answered `poll` seconds ago (or
//! nothing, to model a host without a token or with GitHub unreachable). It compares policies on
//! the same workload and checks invariants at every step: never more runners online than the
//! limit, never a job cut, every job eventually run.
//!
//! A seat that a decision frees goes to the runner the decision names (`Decision::to`), as the
//! single runyard-master of 0.18 does; a seat freed otherwise goes to the first waiter in
//! [`seats::ranked`] order.

use crate::seats::{self, Decision, Look, Need, Seat};
use std::collections::{BTreeMap, BTreeSet};

/// A small, deterministic random source (xorshift64*), so that runs repeat exactly.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// A number in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// A number in [lo, hi].
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + self.next_u64() % (hi - lo + 1)
    }
}

/// One repository's jobs.
#[derive(Debug, Clone)]
pub struct Repo {
    pub name: String,
    /// Runners of the repository on the host.
    pub runners: usize,
    /// Mean seconds between pushes (each push queues `jobs_per_push` jobs).
    pub mean_gap: f64,
    pub jobs_per_push: usize,
    /// Each job takes a number of seconds in this range.
    pub duration: (u64, u64),
}

/// The scheduler's settings for a run.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Seats of the host.
    pub limit: usize,
    /// Seconds an idle runner keeps its seat before giving it up by turns.
    pub dwell: f64,
    /// Seconds between runyard-master's looks.
    pub look_every: u64,
    /// Seconds between questions to GitHub; None: no demand (turns only).
    pub poll: Option<u64>,
}

/// A run's workload and settings.
#[derive(Debug, Clone)]
pub struct Scenario {
    pub repos: Vec<Repo>,
    pub policy: Policy,
    /// Seconds from a seat to online.
    pub startup: u64,
    /// Seconds to simulate (no new pushes after it; the run ends when every job is done).
    pub horizon: u64,
    pub seed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    /// Offline, waiting for a seat, since.
    Waiting(f64),
    /// Holds a seat (since), online at `online_at`.
    Starting { since: f64, online_at: u64 },
    /// Online; busy until the end of its job, or idle.
    Online { since: f64, job: Option<usize> },
}

#[derive(Debug, Clone)]
struct Runner {
    unit: String,
    group: String,
    state: State,
}

#[derive(Debug, Clone)]
struct Job {
    group: String,
    queued_at: u64,
    duration: u64,
    started_at: Option<u64>,
    ended_at: Option<u64>,
}

/// What a run measured.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub jobs: usize,
    /// Seconds from queued to started: mean, 90th percentile, maximum.
    pub wait_mean: f64,
    pub wait_p90: u64,
    pub wait_max: u64,
    /// Seconds from the first push to the last job's end.
    pub makespan: u64,
    /// Seats given up by a decision.
    pub moves: usize,
    /// Seat-seconds spent offline or idle while some job was queued (a seat that could have
    /// worked).
    pub wasted_slot_seconds: u64,
    /// Broken invariants (empty when the run was sound).
    pub violations: Vec<String>,
}

/// Run a scenario to the end (every job done, or a hard stop at 4 × horizon + one day).
pub fn run(sc: &Scenario) -> Report {
    let mut rng = Rng::new(sc.seed);
    let mut runners: Vec<Runner> = vec![];
    for r in &sc.repos {
        for n in 1..=r.runners {
            runners.push(Runner {
                unit: format!("runyard-runner@{}.{n}.service", r.name),
                group: format!("runyard-runner@{}", r.name),
                state: State::Waiting(0.0),
            });
        }
    }
    // pushes over the horizon
    let mut arrivals: Vec<(u64, usize)> = vec![];
    for (i, r) in sc.repos.iter().enumerate() {
        let mut t = 0.0;
        loop {
            t += -r.mean_gap * (1.0 - rng.unit()).ln();
            if t >= sc.horizon as f64 {
                break;
            }
            arrivals.push((t as u64, i));
        }
    }
    arrivals.sort();
    let mut jobs: Vec<Job> = vec![];
    let mut next_arrival = 0;
    let mut last_busy: BTreeMap<String, f64> = BTreeMap::new();
    let mut demand: Option<crate::fresh::Fresh<BTreeMap<String, Need>>> = None;
    let mut rep = Report::default();
    let stop = sc.horizon * 4 + 86_400;
    let mut t: u64 = 0;
    loop {
        let now = t as f64;
        // pushes
        while let Some(&(at, i)) = arrivals.get(next_arrival) {
            if at > t {
                break;
            }
            if let Some(r) = sc.repos.get(i) {
                for _ in 0..r.jobs_per_push {
                    jobs.push(Job {
                        group: format!("runyard-runner@{}", r.name),
                        queued_at: t,
                        duration: rng.range(r.duration.0, r.duration.1),
                        started_at: None,
                        ended_at: None,
                    });
                }
            }
            next_arrival += 1;
        }
        // jobs end
        for r in runners.iter_mut() {
            if let State::Online {
                since,
                job: Some(j),
            } = r.state
                && let Some(job) = jobs.get_mut(j)
                && job.started_at.map(|s| s + job.duration) == Some(t)
            {
                job.ended_at = Some(t);
                last_busy.insert(r.unit.clone(), now);
                r.state = State::Online { since, job: None };
            }
        }
        // runners come online
        for r in runners.iter_mut() {
            if let State::Starting { since, online_at } = r.state
                && online_at <= t
            {
                r.state = State::Online { since, job: None };
            }
        }
        // GitHub hands queued jobs to idle online runners of their repository, oldest first
        for (j, job) in jobs.iter_mut().enumerate() {
            if job.started_at.is_some() {
                continue;
            }
            if let Some(r) = runners.iter_mut().find(|r| {
                r.group == job.group && matches!(r.state, State::Online { job: None, .. })
            }) && let State::Online { since, .. } = r.state
            {
                job.started_at = Some(t);
                last_busy.insert(r.unit.clone(), now);
                r.state = State::Online {
                    since,
                    job: Some(j),
                };
            }
        }
        // the demand as GitHub would answer it
        if let Some(poll) = sc.policy.poll
            && t.is_multiple_of(poll.max(1))
        {
            let mut d: BTreeMap<String, Need> = sc
                .repos
                .iter()
                .map(|r| (format!("runyard-runner@{}", r.name), Need::default()))
                .collect();
            for job in jobs.iter().filter(|j| j.started_at.is_none()) {
                if let Some(n) = d.get_mut(&job.group) {
                    n.queued += 1;
                    n.oldest = n.oldest.max(t - job.queued_at);
                }
            }
            demand = crate::fresh::classify(Some((d, 0)), 0).fresh();
        }
        // the seat queue: waiters claim free seats in ranked order
        let holders = seats_of(&runners, true);
        let free = sc.policy.limit.saturating_sub(holders.len());
        if free > 0 {
            let waiters = seats_of(&runners, false);
            let order = seats::ranked(&waiters, &holders, demand.as_ref());
            for u in order.iter().take(free) {
                if let Some(r) = runners.iter_mut().find(|r| &r.unit == u) {
                    r.state = State::Starting {
                        since: now,
                        online_at: t + sc.startup,
                    };
                }
            }
        }
        // runyard-master
        if t.is_multiple_of(sc.policy.look_every.max(1)) {
            let holders = seats_of(&runners, true);
            let waiters = seats_of(&runners, false);
            let started: BTreeSet<String> = runners
                .iter()
                .filter(|r| matches!(r.state, State::Online { .. }))
                .map(|r| r.unit.clone())
                .collect();
            let busy: BTreeSet<String> = runners
                .iter()
                .filter(|r| matches!(r.state, State::Online { job: Some(_), .. }))
                .map(|r| r.unit.clone())
                .collect();
            let look = Look {
                waiters: &waiters,
                holders: &holders,
                started: &started,
                busy: &busy,
                last_busy: &last_busy,
                now,
                offline: &BTreeMap::new(),
            };
            let d = seats::decide(&look, sc.policy.limit, demand.as_ref(), sc.policy.dwell);
            if let Some(d) = d {
                let u = d.unit().to_string();
                if busy.contains(&u) {
                    rep.violations.push(format!(
                        "t={t}: {u} was told to give its seat up during a job"
                    ));
                }
                if let Decision::Shed { .. } = d {
                    rep.violations
                        .push(format!("t={t}: shed with a constant limit ({u})"));
                }
                if let Some(r) = runners.iter_mut().find(|r| r.unit == u) {
                    r.state = State::Waiting(now);
                }
                // the seat goes to the runner it was meant for
                if let Some(to) = d.to()
                    && let Some(r) = runners.iter_mut().find(|r| r.unit == to)
                    && matches!(r.state, State::Waiting(_))
                {
                    r.state = State::Starting {
                        since: now,
                        online_at: t + sc.startup,
                    };
                }
                rep.moves += 1;
            }
        }
        // invariants and waste
        let online = runners
            .iter()
            .filter(|r| !matches!(r.state, State::Waiting(_)))
            .count();
        if online > sc.policy.limit {
            rep.violations.push(format!(
                "t={t}: {online} runners hold seats, the limit is {}",
                sc.policy.limit
            ));
        }
        if jobs.iter().any(|j| j.started_at.is_none()) {
            let working = runners
                .iter()
                .filter(|r| matches!(r.state, State::Online { job: Some(_), .. }))
                .count();
            rep.wasted_slot_seconds += sc.policy.limit.saturating_sub(working) as u64;
        }
        let done = next_arrival >= arrivals.len() && jobs.iter().all(|j| j.ended_at.is_some());
        if done || t >= stop {
            if !done {
                let left = jobs.iter().filter(|j| j.ended_at.is_none()).count();
                rep.violations
                    .push(format!("{left} job(s) never ran to the end (starved)"));
            }
            break;
        }
        t += 1;
    }
    let mut waits: Vec<u64> = jobs
        .iter()
        .filter_map(|j| j.started_at.map(|s| s - j.queued_at))
        .collect();
    waits.sort_unstable();
    rep.jobs = jobs.len();
    if !waits.is_empty() {
        rep.wait_mean = waits.iter().sum::<u64>() as f64 / waits.len() as f64;
        let i = ((waits.len() as f64 * 0.9).ceil() as usize).saturating_sub(1);
        rep.wait_p90 = waits.get(i).copied().unwrap_or(0);
        rep.wait_max = waits.last().copied().unwrap_or(0);
    }
    rep.makespan = jobs.iter().filter_map(|j| j.ended_at).max().unwrap_or(0);
    rep
}

fn seats_of(runners: &[Runner], holding: bool) -> Vec<Seat> {
    runners
        .iter()
        .filter_map(|r| {
            let since = match r.state {
                State::Waiting(s) if !holding => s,
                State::Starting { since, .. } | State::Online { since, .. } if holding => since,
                _ => return None,
            };
            Some(Seat {
                unit: r.unit.clone(),
                group: r.group.clone(),
                since,
            })
        })
        .collect()
}

/// The workload of the measurements: three private repositories with three runners each on a
/// host of three seats (about 60 % busy); one busy (a push every 20 minutes, 3 jobs of 3–15 minutes), two
/// quieter.
pub fn lab_like(seed: u64, poll: Option<u64>) -> Scenario {
    let repo = |name: &str, gap: f64, jobs: usize, d: (u64, u64)| Repo {
        name: name.to_string(),
        runners: 3,
        mean_gap: gap,
        jobs_per_push: jobs,
        duration: d,
    };
    Scenario {
        repos: vec![
            repo("example.analysis", 1200.0, 3, (180, 900)),
            repo("example.model", 1800.0, 2, (120, 600)),
            repo("example.paper", 3600.0, 1, (60, 300)),
        ],
        policy: Policy {
            limit: 3,
            dwell: 30.0,
            look_every: 2,
            poll,
        },
        startup: 10,
        horizon: 8 * 3600,
        seed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_sound_and_repeats_exactly() {
        for poll in [None, Some(15)] {
            let a = run(&lab_like(7, poll));
            assert!(a.violations.is_empty(), "{:?}", a.violations);
            assert!(a.jobs > 0);
            assert_eq!(a, run(&lab_like(7, poll)));
        }
    }

    #[test]
    fn the_demand_moves_fewer_seats_than_turns() {
        // the same workloads: with the demand, seats move only toward queued jobs
        for seed in 1..=5 {
            let turns = run(&lab_like(seed, None));
            let demand = run(&lab_like(seed, Some(15)));
            assert!(
                demand.moves < turns.moves,
                "seed {seed}: {} moves with the demand, {} by turns",
                demand.moves,
                turns.moves
            );
        }
    }

    #[test]
    fn turns_without_the_demand_stay_close_to_the_demand() {
        // the fallback when GitHub cannot be asked: what the host sees stands in for the demand
        for seed in 1..=5 {
            let turns = run(&lab_like(seed, None));
            let demand = run(&lab_like(seed, Some(15)));
            assert!(
                turns.wait_mean <= 2.0 * demand.wait_mean + 60.0,
                "seed {seed}: mean wait {:.0} s by turns, {:.0} s with the demand",
                turns.wait_mean,
                demand.wait_mean
            );
        }
    }

    #[test]
    fn a_lone_repository_is_never_starved() {
        let mut sc = lab_like(3, Some(15));
        // a burst far beyond its runners
        if let Some(r) = sc.repos.get_mut(2) {
            r.jobs_per_push = 8;
        }
        let rep = run(&sc);
        assert!(rep.violations.is_empty(), "{:?}", rep.violations);
    }
}
