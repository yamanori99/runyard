//! Invariants of the scheduler's decisions over arbitrary hosts (proptest), and of whole
//! simulated runs over arbitrary workloads.

use proptest::prelude::*;
use runyard_sched::seats::{self, Decision, Look, Need, Seat};
use runyard_sched::sim;
use std::collections::{BTreeMap, BTreeSet};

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
        prop::option::of(prop::collection::vec((0u8..4, 0u32..5, 0u64..600), 0..4)),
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
                limit,
                demand: demand.map(|d| {
                    d.into_iter()
                        .map(|(r, q, o)| {
                            (
                                group(r),
                                Need {
                                    queued: q,
                                    oldest: o,
                                    other_labels: 0,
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
        if let Some(d) = seats::decide(&h.look(), h.limit, h.demand.as_ref(), h.dwell) {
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
        match seats::decide(&h.look(), h.limit, h.demand.as_ref(), h.dwell) {
            Some(Decision::Shed { held, limit, .. }) => {
                prop_assert!(held > limit);
                prop_assert_eq!(held, h.holders.len());
            }
            Some(Decision::Idle { secs, to, .. }) => {
                prop_assert!(h.demand.is_none());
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
            None => {}
        }
    }

    /// With the demand known and nothing queued anywhere, seats stay where they are (unless the
    /// limit was lowered).
    #[test]
    fn nothing_queued_moves_nothing(mut h in host()) {
        let quiet: BTreeMap<String, Need> = (0..4).map(|r| (group(r), Need::default())).collect();
        h.demand = Some(quiet);
        let d = seats::decide(&h.look(), h.limit, h.demand.as_ref(), h.dwell);
        prop_assert!(d.is_none() || matches!(d, Some(Decision::Shed { .. })), "{d:?}");
    }

    /// The ranking is an order of exactly the waiters, and the same host gives the same answer.
    #[test]
    fn ranking_is_a_permutation_and_decisions_repeat(h in host()) {
        let order = seats::ranked(&h.waiters, &h.holders, h.demand.as_ref());
        let mut a: Vec<&str> = order.iter().map(String::as_str).collect();
        let mut b: Vec<&str> = h.waiters.iter().map(|s| s.unit.as_str()).collect();
        a.sort_unstable();
        b.sort_unstable();
        prop_assert_eq!(a, b);
        prop_assert_eq!(
            seats::decide(&h.look(), h.limit, h.demand.as_ref(), h.dwell),
            seats::decide(&h.look(), h.limit, h.demand.as_ref(), h.dwell)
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

proptest! {
    /// The default thread count is between 1 and the CPUs and does not grow as more jobs run.
    #[test]
    fn thread_default_is_bounded_and_falls_with_more_jobs(cpus in 0u32..=128, online in 0u32..=16, slots in 0u32..=16) {
        let n = runyard_sched::threads::threads(cpus, online, slots);
        prop_assert!(n >= 1 && n <= cpus.max(1));
        prop_assert!(runyard_sched::threads::threads(cpus, online + 1, slots) <= n);
    }
}
