//! Invariants of the scheduler's decisions over arbitrary hosts (proptest), and of whole
//! simulated runs over arbitrary workloads.

use proptest::prelude::*;
use runyard_scheduler::fresh::{Fresh, classify};
use runyard_scheduler::seats::{self, Decision, Look, Need, Seat};
use runyard_scheduler::sim;
use std::collections::{BTreeMap, BTreeSet};

/// The demand as runyard-master gets it: fresh, as scout wrote it a moment ago.
fn fresh(d: &Option<BTreeMap<String, Need>>) -> Option<Fresh<BTreeMap<String, Need>>> {
    d.clone().and_then(|d| classify(Some((d, 0)), 0).fresh())
}

/// A host: runners of up to 4 repositories, each holding a seat or waiting, some started, some
/// busy; a limit; and maybe a demand.
#[derive(Debug, Clone)]
struct Host {
    waiters: Vec<Seat>,
    holders: Vec<Seat>,
    started: BTreeSet<String>,
    busy: BTreeSet<String>,
    last_busy: BTreeMap<String, f64>,
    now: f64,
    /// waiters offline for a week or longer (the keepalive); empty unless a test sets it
    offline: BTreeMap<String, u64>,
    limit: usize,
    demand: Option<BTreeMap<String, Need>>,
    dwell: f64,
}

impl Host {
    fn look(&self) -> Look<'_> {
        Look {
            waiters: &self.waiters,
            holders: &self.holders,
            started: &self.started,
            busy: &self.busy,
            last_busy: &self.last_busy,
            now: self.now,
            offline: &self.offline,
        }
    }
}

fn group(r: u8) -> String {
    format!("runyard-runner@example.r{r}")
}

fn host() -> impl Strategy<Value = Host> {
    // each runner: (repository, holds a seat, started, busy, since, last busy)
    let runner = (
        0u8..4,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        0u32..1000,
        prop::option::of(0u32..1000),
    );
    (
        prop::collection::vec(runner, 0..12),
        0usize..6,
        prop::option::of(prop::collection::vec(
            (0u8..4, 0u32..5, 0u64..600, prop::bool::weighted(0.25)),
            0..4,
        )),
        1000u32..1200,
        0u32..60,
    )
        .prop_map(|(rs, limit, demand, now, dwell)| {
            let mut h = Host {
                waiters: vec![],
                holders: vec![],
                started: BTreeSet::new(),
                busy: BTreeSet::new(),
                last_busy: BTreeMap::new(),
                now: f64::from(now),
                offline: BTreeMap::new(),
                limit,
                demand: demand.map(|d| {
                    d.into_iter()
                        .map(|(r, q, o, unknown)| {
                            (
                                group(r),
                                Need {
                                    queued: if unknown { 0 } else { q },
                                    oldest: o,
                                    other_labels: 0,
                                    names: vec![],
                                    jobs: vec![],
                                    unknown,
                                },
                            )
                        })
                        .collect()
                }),
                dwell: f64::from(dwell),
            };
            for (i, (r, holds, started, busy, since, lb)) in rs.into_iter().enumerate() {
                let s = Seat {
                    unit: format!("runyard-runner@example.r{r}.{i}.service"),
                    group: group(r),
                    since: f64::from(since),
                };
                if holds {
                    if started {
                        h.started.insert(s.unit.clone());
                        if busy {
                            h.busy.insert(s.unit.clone());
                        }
                    }
                    if let Some(t) = lb {
                        h.last_busy.insert(s.unit.clone(), f64::from(t));
                    }
                    h.holders.push(s);
                } else {
                    h.waiters.push(s);
                }
            }
            h
        })
}

proptest! {
    /// Only an idle runner (holding a seat, fully started, no job) is ever told to give its seat
    /// up: a job is never cut.
    #[test]
    fn only_an_idle_holder_gives_its_seat_up(h in host()) {
        if let Some(d) = seats::decide(&h.look(), h.limit, fresh(&h.demand).as_ref(), h.dwell) {
            let u = d.unit();
            prop_assert!(h.holders.iter().any(|s| s.unit == u), "{u} holds no seat");
            prop_assert!(h.started.contains(u), "{u} is not online yet");
            prop_assert!(!h.busy.contains(u), "{u} has a job");
        }
    }

    /// Shedding happens exactly when more runners hold seats than the limit allows; a turn only
    /// when every seat is taken and someone waits.
    #[test]
    fn a_seat_moves_only_for_a_reason(h in host()) {
        match seats::decide(&h.look(), h.limit, fresh(&h.demand).as_ref(), h.dwell) {
            Some(Decision::Shed { held, limit, .. }) => {
                prop_assert!(held > limit);
                prop_assert_eq!(held, h.holders.len());
            }
            Some(Decision::Idle { unit, secs, to }) => {
                // a turn: nothing is known of the queue, or not of the repository it is meant for
                if let Some(need) = &h.demand {
                    let tg = h.waiters.iter().find(|s| s.unit == to).map(|s| &s.group);
                    prop_assert!(tg.and_then(|g| need.get(g)).is_some_and(|n| n.unknown));
                    let ug = h.holders.iter().find(|s| s.unit == unit).map(|s| &s.group);
                    let q = ug.and_then(|g| need.get(g)).map_or(0, |n| n.queued);
                    let idle = h.holders.iter().filter(|s| Some(&s.group) == ug
                        && h.started.contains(&s.unit) && !h.busy.contains(&s.unit)).count();
                    prop_assert!(idle > q as usize, "a turn took a seat a queued job needs");
                }
                prop_assert_eq!(h.holders.len(), h.limit);
                prop_assert!(secs as f64 >= h.dwell - 1.0);
                prop_assert!(h.waiters.iter().any(|s| s.unit == to));
                // the repository it is meant for has no idle runner online
                let tg = h.waiters.iter().find(|s| s.unit == to).map(|s| s.group.clone());
                let idle_there = h.holders.iter().any(|s| {
                    Some(&s.group) == tg.as_ref()
                        && h.started.contains(&s.unit)
                        && !h.busy.contains(&s.unit)
                });
                prop_assert!(!idle_there, "a seat went to a repository with an idle runner");
            }
            Some(Decision::Demand { unit, to, queued }) => {
                prop_assert_eq!(h.holders.len(), h.limit);
                prop_assert!(queued > 0);
                let tg = &h.waiters.iter().find(|s| s.unit == to).map(|s| s.group.clone());
                let ug = h.holders.iter().find(|s| s.unit == unit).map(|s| s.group.clone());
                prop_assert!(tg.is_some() && tg != &ug, "a seat moved within one repository");
            }
            Some(Decision::Keepalive { .. }) => {
                prop_assert!(false, "a keepalive without a runner offline for a week");
            }
            None => {}
        }
    }

    /// A runner on standby for a week or longer gets a seat only from an idle runner, of a
    /// repository with no job queued for it; and the seat goes to the one offline longest.
    #[test]
    fn the_keepalive_cuts_no_job_and_takes_no_needed_seat(
        mut h in host(),
        off in prop::collection::vec(0u64..(20 * 86400), 0..12),
    ) {
        for (w, o) in h.waiters.iter().zip(off) {
            h.offline.insert(w.unit.clone(), o);
        }
        if let Some(d) = seats::decide(&h.look(), h.limit, fresh(&h.demand).as_ref(), h.dwell) {
            let u = d.unit();
            prop_assert!(h.started.contains(u) && !h.busy.contains(u), "{u} is not idle");
            if let Decision::Keepalive { to, .. } = &d {
                let longest = h.offline.values().max().copied().unwrap_or(0);
                prop_assert!(longest >= seats::KEEPALIVE);
                prop_assert_eq!(h.offline.get(to).copied(), Some(longest));
                if let Some(need) = &h.demand {
                    let g = h.holders.iter().find(|s| s.unit == u).map(|s| s.group.clone());
                    let q = g.as_ref().and_then(|g| need.get(g)).map_or(0, |n| n.queued);
                    let idle = h.holders.iter().filter(|s| Some(&s.group) == g.as_ref()
                        && h.started.contains(&s.unit) && !h.busy.contains(&s.unit)).count();
                    prop_assert!(idle > q as usize, "took a seat its repository needs");
                }
            } else {
                prop_assert!(h.offline.values().all(|o| *o < seats::KEEPALIVE) || h.holders.len() > h.limit
                    || seats::keepalive(&h.look(), fresh(&h.demand).as_ref(), h.dwell).is_none());
            }
        }
    }

    /// With the demand known and nothing queued anywhere, seats stay where they are (unless the
    /// limit was lowered).
    #[test]
    fn nothing_queued_moves_nothing(mut h in host()) {
        let quiet: BTreeMap<String, Need> = (0..4).map(|r| (group(r), Need::default())).collect();
        h.demand = Some(quiet);
        let d = seats::decide(&h.look(), h.limit, fresh(&h.demand).as_ref(), h.dwell);
        prop_assert!(d.is_none() || matches!(d, Some(Decision::Shed { .. })), "{d:?}");
    }

    /// A demand too old to act on is no demand: the decision is the one without it (seats by
    /// turns), never one that moves a seat because of what was queued back then.
    #[test]
    fn a_stale_demand_decides_nothing(h in host(), late in 1u64..100_000) {
        let stale = h.demand.clone().and_then(|d| classify(Some((d, 90 + late)), 90).fresh());
        prop_assert!(stale.is_none());
        prop_assert_eq!(
            seats::decide(&h.look(), h.limit, stale.as_ref(), h.dwell),
            seats::decide(&h.look(), h.limit, None, h.dwell)
        );
    }

    /// The ranking is an order of exactly the waiters, and the same host gives the same answer.
    #[test]
    fn ranking_is_a_permutation_and_decisions_repeat(h in host()) {
        let order = seats::ranked(&h.waiters, &h.holders, fresh(&h.demand).as_ref());
        let mut a: Vec<&str> = order.iter().map(String::as_str).collect();
        let mut b: Vec<&str> = h.waiters.iter().map(|s| s.unit.as_str()).collect();
        a.sort_unstable();
        b.sort_unstable();
        prop_assert_eq!(a, b);
        prop_assert_eq!(
            seats::decide(&h.look(), h.limit, fresh(&h.demand).as_ref(), h.dwell),
            seats::decide(&h.look(), h.limit, fresh(&h.demand).as_ref(), h.dwell)
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Whole runs over arbitrary workloads: never more runners online than the limit, never a job
    /// cut, every job run to the end.
    #[test]
    fn simulated_runs_are_sound(
        seed in any::<u64>(),
        limit in 1usize..5,
        poll in prop::option::of(5u64..60),
        repos in prop::collection::vec((1usize..4, 300.0f64..3600.0, 1usize..5, 30u64..900), 1..4),
    ) {
        let mut sc = sim::lab_like(seed, poll);
        sc.policy.limit = limit;
        sc.horizon = 2 * 3600;
        sc.repos = repos
            .into_iter()
            .enumerate()
            .map(|(i, (runners, gap, jobs, d))| sim::Repo {
                name: format!("example.r{i}"),
                runners,
                mean_gap: gap,
                jobs_per_push: jobs,
                duration: (d / 2, d),
            })
            .collect();
        let rep = sim::run(&sc);
        prop_assert!(rep.violations.is_empty(), "{:?}", rep.violations);
    }
}

// ---- memory (M1-M4) ---------------------------------------------------------------------------

use runyard_scheduler::memory::{self, GIB, Job, MIB};

/// Up to 6 jobs on a budget of 4-64 GiB divided by 1-6 slots, each using 0-1.5 budgets.
fn jobs_strategy() -> impl Strategy<Value = (Vec<Job>, u64, u64)> {
    (4u64..=64, 1u64..=6).prop_flat_map(|(gib, slots)| {
        let budget = gib * GIB;
        let share = budget / slots;
        proptest::collection::vec(
            (
                0..=budget * 3 / 2 / MIB,
                0..=budget / MIB,
                any::<bool>(),
                any::<bool>(),
                0..=budget * 3 / 2 / MIB,
            ),
            0..=6,
        )
        .prop_map(move |v| {
            let jobs = v
                .into_iter()
                .enumerate()
                .map(|(i, (c, h, busy, waiting, e))| Job {
                    unit: format!("u{i}"),
                    current: c * MIB,
                    high: (h * MIB).max(share),
                    busy,
                    waiting,
                    expected: e * MIB,
                })
                .collect();
            (jobs, share, budget)
        })
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// memory.high stays between the share and the budget, and a job is never held below what
    /// it uses while the jobs fit in the budget (no slowing without competition).
    #[test]
    fn memory_high_is_within_the_promise((jobs, share, budget) in jobs_strategy()) {
        // an idle runner holds what it uses; a job its share at least
        let held: u64 = jobs
            .iter()
            .map(|j| if j.busy { j.current.max(share) } else { j.current })
            .sum();
        for (u, v) in memory::highs(&jobs, share, budget) {
            prop_assert!(v >= share && v <= budget, "{u}: {v} outside [{share}, {budget}]");
            let j = jobs.iter().find(|j| j.unit == u);
            prop_assert!(j.is_some());
            if let Some(j) = j
                && held <= budget
            {
                prop_assert!(v >= j.current.min(budget), "{u} held below its use without competition");
            }
        }
    }

    /// M4 never stops a job within its share or an idle runner, and stops nothing unless another
    /// job, within its share, waits for memory.
    #[test]
    fn only_a_job_beyond_its_share_is_ever_stopped(
        (jobs, share, _b) in jobs_strategy(),
        t in 0.0f64..700.0,
        short in any::<bool>(),
        // memory-stop-after-seconds, over its whole range
        after in 10.0f64..=600.0,
    ) {
        if let Some(v) = memory::victim(&jobs, share, t, short, after) {
            prop_assert!(short, "M4 acted with memory left in the budget");
            prop_assert!(v.busy && v.current > share);
            prop_assert!(t >= after);
            prop_assert!(jobs.iter().any(|j| j.unit != v.unit && j.busy && j.waiting && j.current <= share));
            prop_assert!(jobs.iter().filter(|j| j.busy).all(|j| j.current.saturating_sub(share) <= v.current - share));
        }
    }

    /// Admission (M1) never lets the online runners need more than the budget, and a runner
    /// with a job never gives its seat up; shedding brings the need down by idle runners only.
    #[test]
    fn admission_keeps_the_known_needs_within_the_budget((jobs, share, budget) in jobs_strategy(), avail in 0u64..=64 * 1024) {
        let need: u64 = jobs.iter().map(|j| memory::committed(j, share)).sum();
        if memory::admit(avail * MIB, budget, &jobs, share).is_ok() {
            prop_assert!(need + share <= budget);
        }
        // method E: a runner counted as the queued job it stands for, a share at least
        for next in [0, share / 2, share * 2, budget] {
            if memory::admit_one(avail * MIB, budget, &jobs, share, next).is_ok() {
                prop_assert!(need + next.max(share) <= budget);
            }
        }
        let none = std::collections::BTreeSet::new();
        if let Some(s) = memory::shed(budget, &jobs, share, &none) {
            prop_assert!(!s.busy && need > budget);
        }
        if need > budget && jobs.iter().any(|j| !j.busy) {
            prop_assert!(memory::shed(budget, &jobs, share, &none).is_some());
        }
        // a runner GitHub may be handing a job to never gives its seat up
        let handing: std::collections::BTreeSet<String> =
            jobs.iter().step_by(2).map(|j| j.unit.clone()).collect();
        if let Some(s) = memory::shed(budget, &jobs, share, &handing) {
            prop_assert!(!s.busy && !handing.contains(&s.unit));
        }
    }

    /// A job that runs alone (the other runners idle) is never stopped, and never held below
    /// what it uses within the budget, whatever the share.
    #[test]
    fn a_job_alone_is_left_alone(
        (jobs, share, budget) in jobs_strategy(),
        t in 0.0f64..700.0,
        after in 10.0f64..=600.0,
    ) {
        let mut jobs = jobs;
        for (i, j) in jobs.iter_mut().enumerate() {
            j.busy = i == 0;
        }
        prop_assert!(memory::victim(&jobs, share, t, true, after).is_none());
        let others: u64 = jobs.iter().skip(1).map(|j| j.current).sum();
        if let Some(j) = jobs.first()
            && j.current.saturating_add(others) <= budget
        {
            for (u, v) in memory::highs(&jobs, share, budget) {
                if u == j.unit {
                    prop_assert!(v >= j.current.min(budget), "{u} squeezed to {v} running alone");
                }
            }
        }
    }
}

proptest! {
    /// The default thread count is between 1 and the CPUs and does not grow as more jobs run.
    #[test]
    fn thread_default_is_bounded_and_falls_with_more_jobs(cpus in 0u32..=128, online in 0u32..=16, slots in 0u32..=16) {
        let n = runyard_scheduler::threads::threads(cpus, online, slots);
        prop_assert!(n >= 1 && n <= cpus.max(1));
        prop_assert!(runyard_scheduler::threads::threads(cpus, online + 1, slots) <= n);
    }
}

mod inventory_properties {
    use proptest::prelude::*;
    use runyard_scheduler::inventory::{Class, Proc, UBUNTU_SERVICES, process, runner_user};
    use std::collections::BTreeSet;

    fn name() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9-]{0,12}"
    }

    proptest! {
        /// Nothing is expected without a reason in the list: a service that is neither a stock
        /// one, systemd's own, nor declared is never passed over.
        #[test]
        fn what_the_list_does_not_name_is_never_expected(svc in name(), comm in name()) {
            prop_assume!(!svc.starts_with("systemd-") && !UBUNTU_SERVICES.contains(&svc.as_str()));
            let p = Proc { pid: 500, ppid: 1, user: "root".into(), cgroup: format!("/system.slice/{svc}.service"), comm };
            prop_assert_ne!(process(&p, &BTreeSet::new()).class, Class::Expected);
            let declared: BTreeSet<String> = [svc.clone()].into();
            prop_assert_eq!(process(&p, &declared).class, Class::Expected);
        }

        /// A runner user's process is expected only inside a runner unit under runyard.slice;
        /// anywhere else it fails, whatever else is declared.
        #[test]
        fn a_runner_users_process_outside_its_unit_always_fails(
            rest in name(),
            slice in prop::sample::select(vec!["/system.slice/", "/user.slice/", "/runyard.slice/runyard-system.slice/", "/"]),
            svc in name(),
        ) {
            let user = format!("ry-{rest}");
            prop_assert!(runner_user(&user));
            let p = Proc { pid: 500, ppid: 1, user, cgroup: format!("{slice}{svc}.service"), comm: "sh".into() };
            let declared: BTreeSet<String> = [svc.clone()].into();
            prop_assert_eq!(process(&p, &declared).class, Class::Unexpected);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// CPU admission holds a seat back only while at least `min_jobs` jobs run (two by default),
    /// and only after the runners have waited for CPU at least `close_pct` for `close_secs`
    /// without a break: for every value the settings `cpu-gate-*` may have.
    #[test]
    fn cpu_admission_needs_two_jobs_and_two_minutes_of_waiting(
        looks in proptest::collection::vec((1.0f64..90.0, proptest::option::of(0.0f64..100.0)), 1..60),
        jobs in 0usize..6,
        close_pct in 10.0f64..=100.0,
        // also at or above close_pct: then there is no band between the two
        open_pct in 0.0f64..=99.0,
        close_secs in 30.0f64..=900.0,
        open_secs in 10.0f64..=900.0,
        min_jobs in 1usize..=16,
        defaults in any::<bool>(),
    ) {
        use runyard_scheduler::cpu;
        let l = if defaults {
            cpu::Limits::default()
        } else {
            cpu::Limits { close_pct, close_secs, open_pct, open_secs, min_jobs }
        };
        let mut g = cpu::Gate::default();
        let mut now = 0.0;
        // the longest run of looks at or above close_pct so far, in seconds
        let (mut run_start, mut longest): (Option<f64>, f64) = (None, 0.0);
        for (dt, p) in looks {
            now += dt;
            g.look(now, p, &l);
            match p {
                Some(v) if v >= l.close_pct => {
                    let s = *run_start.get_or_insert(now);
                    longest = longest.max(now - s);
                }
                _ => run_start = None,
            }
            if g.admit(now, jobs, &l).is_err() {
                prop_assert!(jobs >= l.min_jobs);
                prop_assert!(longest >= l.close_secs);
                prop_assert!(p.is_some());
            }
        }
    }

    /// Whatever a host sets, runyard.slice leaves the OS its room, and the shares never add up
    /// to more than the budget.
    #[test]
    fn no_setting_takes_the_hosts_own_memory(
        total_mib in 1024u64..(1024 * 1024),
        reserve_mib in proptest::option::of(0u64..(2 * 1024 * 1024)),
        swap_mib in proptest::option::of(0u64..(64 * 1024)),
        seats in proptest::option::of(0u32..=16),
    ) {
        use runyard_scheduler::tuning::Tuning;
        let total = total_mib * MIB;
        let t = Tuning {
            reserve: reserve_mib.map(|m| m * MIB),
            swap_per_job: swap_mib.map(|m| m * MIB),
            ..Tuning::default()
        };
        let limits = memory::slice_limits(total, seats, &t);
        prop_assert!(limits.is_some());
        if let Some((max, swap)) = limits {
            prop_assert!(total - max >= memory::OS_ROOM, "{total}: runyard.slice may use {max}");
            prop_assert!(swap <= memory::budget_of(total, &t));
        }
        prop_assert!(memory::reserve_of(total, &t) >= memory::RESERVE_MIN);
        let s = memory::compute(memory::Memory::Auto, total, seats, &t);
        if let (Some(share), Some(n)) = (s.memory, seats) {
            prop_assert!(share * u64::from(n) <= memory::budget_of(total, &t));
            prop_assert!(share * u64::from(n) + memory::RESERVE_MIN <= total);
        }
    }
}
