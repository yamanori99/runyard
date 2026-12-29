//! Seats: a runner is online on GitHub only while it holds one of the host's seats.
//!
//! GitHub hands a job to any idle online runner whose labels match; it does not know a host's
//! limit on concurrent jobs. So the number of runners online never exceeds the limit, and these
//! functions decide which runners hold the seats: [`ranked`] orders the runners waiting for one,
//! [`decide`] picks an online runner to give its seat up.
//!
//! A runner with a job never gives its seat up: only idle runners (online, fully started, no job)
//! are ever chosen.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::fresh::Fresh;

/// Jobs waiting for a repository's runners.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Need {
    /// Queued jobs this host's runners of the repository could take.
    pub queued: u32,
    /// Seconds the oldest of them has waited.
    pub oldest: u64,
    /// Queued self-hosted jobs that ask for a label these runners lack (they are not counted).
    #[serde(default)]
    pub other_labels: u32,
    /// The names of the queued jobs counted in `queued`, as GitHub shows them (what runyard-master
    /// weighs them by, method E).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    /// The same jobs on GitHub, with how long each has waited (for the journal, not for seats).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<Queued>,
    /// What waits for this repository could not be found out (GitHub refuses to say), although
    /// the other repositories' queues are known: the counts above say nothing. Its runners get
    /// seats by turns ([`unseen`]), and keep them a turn's time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknown: bool,
}

/// A queued job: its page on GitHub and how long it has waited (seconds).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Queued {
    pub url: String,
    pub waited: u64,
}

/// A runner that holds a seat or waits for one.
#[derive(Debug, Clone, PartialEq)]
pub struct Seat {
    /// Its systemd unit.
    pub unit: String,
    /// The runners of one repository share a group (the key of the demand).
    pub group: String,
    /// When it claimed its seat, or began to wait (seconds on the host's monotonic clock).
    pub since: f64,
}

/// The waiters in the order they get seats. When the demand is known, a repository with jobs
/// queued for its runners goes first (the longest wait first); then fewer runners of the same
/// repository online; then first come, first served.
pub fn ranked(
    waiters: &[Seat],
    holders: &[Seat],
    demand: Option<&Fresh<BTreeMap<String, Need>>>,
) -> Vec<String> {
    let online = |g: &str| holders.iter().filter(|h| h.group == g).count();
    let mut w: Vec<(bool, u64, usize, f64, &str)> = waiters
        .iter()
        .map(|s| {
            let (wants, oldest) = match demand.and_then(|d| d.get(&s.group)) {
                Some(n) if n.queued > 0 => (true, n.oldest),
                _ => (false, 0),
            };
            (
                !wants,
                u64::MAX - oldest,
                online(&s.group),
                s.since,
                s.unit.as_str(),
            )
        })
        .collect();
    w.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.total_cmp(&b.3))
            .then(a.4.cmp(b.4))
    });
    w.into_iter().map(|x| x.4.to_string()).collect()
}

/// What the host looks like to [`decide`].
#[derive(Debug, Clone, Copy)]
pub struct Look<'a> {
    /// Runners waiting offline for a seat.
    pub waiters: &'a [Seat],
    /// Runners holding a seat (starting or online).
    pub holders: &'a [Seat],
    /// The holders that are fully started (their unit is active).
    pub started: &'a BTreeSet<String>,
    /// The holders running a job now.
    pub busy: &'a BTreeSet<String>,
    /// When each holder last had a job.
    pub last_busy: &'a BTreeMap<String, f64>,
    /// Now, on the same clock as `since` and `last_busy`.
    pub now: f64,
    /// For runners waiting: seconds since each was last online, on the wall clock (it survives
    /// reboots). A waiter missing here has been online recently enough; one never seen online
    /// is given as `u64::MAX`.
    pub offline: &'a BTreeMap<String, u64>,
}

impl Look<'_> {
    /// Online runners that are fully started and have no job: (idle since, seat).
    fn idle(&self) -> Vec<(f64, &Seat)> {
        self.holders
            .iter()
            .filter(|s| self.started.contains(&s.unit))
            .filter(|s| !self.busy.contains(&s.unit))
            .map(|s| {
                (
                    self.last_busy
                        .get(&s.unit)
                        .copied()
                        .unwrap_or(0.0)
                        .max(s.since),
                    s,
                )
            })
            .collect()
    }

    fn idle_of(&self, g: &str) -> usize {
        self.idle().iter().filter(|(_, s)| s.group == g).count()
    }
}

/// A runner that just came online needs a moment to be handed the job it came for.
pub const MIN_HOLD: f64 = 10.0;

/// While jobs of its repository are queued, an idle runner that came online or ended a job this
/// few seconds ago, or any idle runner of it when a job was queued this few seconds ago, may be
/// the one GitHub is handing a job to. Stopped now, it may leave that job assigned to a runner
/// that is gone: the job waits for it, and GitHub cancels it ("not acquired by Runner ... even
/// after multiple attempts"). It keeps its seat this long.
pub const HANDOFF: f64 = 120.0;

/// May GitHub be handing a job to this idle runner (idle since `since`), given what is queued for
/// its repository? See [`HANDOFF`].
pub fn handing(now: f64, since: f64, need: Option<&Need>) -> bool {
    let Some(n) = need.filter(|n| n.queued > 0) else {
        return false;
    };
    let newest = n.jobs.iter().map(|j| j.waited).min();
    now - since < HANDOFF || newest.is_some_and(|w| (w as f64) < HANDOFF)
}

/// GitHub removes a self-hosted runner that has not connected for 14 days. A runner on standby
/// this long (7 days) gets a seat for a while even when nothing asks for it, so that it signs in
/// and keeps its registration.
pub const KEEPALIVE: u64 = 7 * 86400;

/// An online runner gives its seat up, and why.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The limit was lowered: more runners hold seats than it allows.
    Shed {
        unit: String,
        held: usize,
        limit: usize,
    },
    /// Without the demand: it had no job for a while and others wait (turns).
    Idle { unit: String, secs: u64, to: String },
    /// With the demand: another repository has jobs queued that no runner online can take.
    Demand {
        unit: String,
        to: String,
        queued: u32,
    },
    /// A runner has been on standby for [`KEEPALIVE`] or longer: it goes online for a while so
    /// that GitHub does not remove it (`days` is None when it was never seen online).
    Keepalive {
        unit: String,
        to: String,
        days: Option<u64>,
    },
}

impl Decision {
    /// The waiting runner the seat is meant for (none when the limit was lowered).
    pub fn to(&self) -> Option<&str> {
        match self {
            Decision::Shed { .. } => None,
            Decision::Idle { to, .. }
            | Decision::Demand { to, .. }
            | Decision::Keepalive { to, .. } => Some(to),
        }
    }

    /// The runner that gives its seat up.
    pub fn unit(&self) -> &str {
        match self {
            Decision::Shed { unit, .. }
            | Decision::Idle { unit, .. }
            | Decision::Demand { unit, .. }
            | Decision::Keepalive { unit, .. } => unit,
        }
    }
}

impl fmt::Display for Decision {
    /// Why, as the journal says it after the unit's name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Decision::Shed { held, limit, .. } => write!(
                f,
                "gave its seat up: {held} runners held seats, the limit is now {limit}; it waits for a free seat"
            ),
            Decision::Idle { secs, to, .. } => write!(
                f,
                "had no job for {secs} s and gave its seat to {to}; it waits for its next turn"
            ),
            Decision::Demand { to, queued, .. } => write!(
                f,
                "gave its seat to {to}: {queued} job(s) queued for that repository and none waiting for this runner; it waits for its next turn"
            ),
            Decision::Keepalive { to, days, .. } => match days {
                Some(d) => write!(
                    f,
                    "gave its seat to {to}, which has not been online for {d} days (GitHub removes a runner after 14 days offline); it waits for its next turn"
                ),
                None => write!(
                    f,
                    "gave its seat to {to}, which runyard has not seen online (GitHub removes a runner after 14 days offline); it waits for its next turn"
                ),
            },
        }
    }
}

/// One look: should an online runner give its seat up?
///
/// - More holders than `limit`: the runner idle longest gives its seat up (a runner with a job
///   keeps it until the job ends; it is shed at a later look).
/// - Otherwise, only when runners wait and every seat is taken: with the demand known
///   ([`by_demand`]) a seat moves to a repository that needs it, and then to one whose queue is
///   unknown ([`unseen`]); without ([`by_turns`]) the runner idle longest (at least `dwell`
///   seconds) gives its seat to the first waiter of another repository.
pub fn decide(
    look: &Look,
    limit: usize,
    demand: Option<&Fresh<BTreeMap<String, Need>>>,
    dwell: f64,
) -> Option<Decision> {
    if look.holders.len() > limit {
        let need = |g: &str| demand.and_then(|d| d.get(g));
        let mut idle = look.idle();
        idle.retain(|(since, s)| !handing(look.now, *since, need(&s.group)));
        idle.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (_, s) = idle.first()?;
        return Some(Decision::Shed {
            unit: s.unit.clone(),
            held: look.holders.len(),
            limit,
        });
    }
    if look.waiters.is_empty() || look.holders.len() < limit {
        return None;
    }
    if let Some(d) = keepalive(look, demand, dwell) {
        return Some(d);
    }
    match demand {
        Some(need) => by_demand(look, need, dwell).or_else(|| unseen(look, need, dwell)),
        None => by_turns(look, dwell),
    }
}

/// One look while free seats stay empty because memory, disk or the network say no: [`keepalive`],
/// and, with the demand known, [`by_demand`]. An idle runner of a repository with nothing queued
/// (or more idle runners than queued jobs) gives its seat to a repository with jobs queued: M1
/// counts every idle runner as a share at least, so its seat is what keeps the queued job out.
/// Without the demand nothing else moves: no repository is known to need the seat.
pub fn held_back(
    look: &Look,
    demand: Option<&Fresh<BTreeMap<String, Need>>>,
    dwell: f64,
) -> Option<Decision> {
    keepalive(look, demand, dwell).or_else(|| by_demand(look, demand?, dwell))
}

/// How long a runner of `group` is idle before it may give its seat up: [`MIN_HOLD`] when its
/// queue is known, a turn (`dwell`) when it is not, since a job nobody sees may be on its way.
fn least_idle(demand: Option<&Fresh<BTreeMap<String, Need>>>, group: &str, dwell: f64) -> f64 {
    match demand.map(|d| d.get(group).is_some_and(|n| n.unknown)) {
        Some(false) => MIN_HOLD,
        Some(true) => dwell.max(MIN_HOLD),
        None => dwell,
    }
}

/// A runner on standby for [`KEEPALIVE`] or longer (the longest first) gets the seat of the
/// runner idle longest, from a repository that does not need it: with the demand, one with more
/// idle runners online than jobs queued; without, any idle at least `dwell`. A runner with a job
/// is never chosen; with no idle runner the keepalive waits (it has 7 days of margin).
pub fn keepalive(
    look: &Look,
    demand: Option<&Fresh<BTreeMap<String, Need>>>,
    dwell: f64,
) -> Option<Decision> {
    let mut stale: Vec<(u64, &Seat)> = look
        .waiters
        .iter()
        .filter_map(|w| {
            let off = *look.offline.get(&w.unit)?;
            (off >= KEEPALIVE).then_some((off, w))
        })
        .collect();
    stale.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.unit.cmp(&b.1.unit)));
    let (off, target) = stale.first()?;
    let queued = |g: &str| demand.and_then(|d| d.get(g)).map_or(0, |n| n.queued);
    let mut idle: Vec<(f64, &Seat)> = look
        .idle()
        .into_iter()
        .filter(|(since, s)| look.now - since >= least_idle(demand, &s.group, dwell))
        .filter(|(_, s)| demand.is_none() || look.idle_of(&s.group) > queued(&s.group) as usize)
        .filter(|(since, s)| !handing(look.now, *since, demand.and_then(|d| d.get(&s.group))))
        .collect();
    idle.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.unit.cmp(&b.1.unit)));
    let (_, s) = idle.first()?;
    Some(Decision::Keepalive {
        unit: s.unit.clone(),
        to: target.unit.clone(),
        days: (*off != u64::MAX).then_some(off / 86400),
    })
}

/// Without the demand, a repository with no runner online gets a turn once its runners have
/// waited this long: it may have jobs queued that nobody can see.
pub const DISCOVERY: f64 = 300.0;

/// Without the demand (no token, or GitHub cannot be asked), what the host itself shows stands in
/// for it. A seat goes to, in this order:
///
/// 1. a repository with no runner online whose runners have waited at least [`DISCOVERY`]
///    seconds (the longest first): it may have jobs queued that nobody sees;
/// 2. a repository whose runners online all have a job: it is busy, and more of its jobs likely
///    wait (the one with the fewest runners online first).
///
/// The seat comes from the runner idle longest (at least `dwell`) of another repository. A
/// repository with an idle runner online gets no seat: it can already take a job.
pub fn by_turns(look: &Look, dwell: f64) -> Option<Decision> {
    turn(look, dwell, |_| true, |_, _| true)
}

/// With the demand known but for some repositories ([`Need::unknown`]), and no seat to move for
/// a job that is known to wait: those repositories get seats as in [`by_turns`], from an idle
/// runner that no queued job needs. A repository with a known queue gets none this way: with a
/// job queued, [`by_demand`] sees to it.
pub fn unseen(look: &Look, need: &Fresh<BTreeMap<String, Need>>, dwell: f64) -> Option<Decision> {
    let queued = |g: &str| need.get(g).map_or(0, |n| n.queued);
    turn(
        look,
        dwell,
        |g| need.get(g).is_some_and(|n| n.unknown),
        |since, s| {
            look.idle_of(&s.group) > queued(&s.group) as usize
                && !handing(look.now, since, need.get(&s.group))
        },
    )
}

/// One turn: a seat for a waiter whose group `may_get` one, from an idle runner that `may_give`
/// its own (idle since, seat).
fn turn(
    look: &Look,
    dwell: f64,
    may_get: impl Fn(&str) -> bool,
    may_give: impl Fn(f64, &Seat) -> bool,
) -> Option<Decision> {
    let online = |g: &str| look.holders.iter().filter(|h| h.group == g).count();
    let busy_of = |g: &str| {
        look.holders
            .iter()
            .filter(|h| h.group == g && look.busy.contains(&h.unit))
            .count()
    };
    // (tier, key, since, unit) for each waiter that could take a seat
    let mut targets: Vec<(u8, f64, f64, &Seat)> = look
        .waiters
        .iter()
        .filter(|w| may_get(&w.group))
        .filter_map(|w| {
            let on = online(&w.group);
            if on == 0 {
                (look.now - w.since >= DISCOVERY).then_some((0, w.since, w.since, w))
            } else if busy_of(&w.group) == on && look.idle_of(&w.group) == 0 {
                Some((1, on as f64, w.since, w))
            } else {
                None
            }
        })
        .collect();
    targets.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.total_cmp(&b.1))
            .then(a.2.total_cmp(&b.2))
            .then(a.3.unit.cmp(&b.3.unit))
    });
    let (_, _, _, target) = targets.first()?;
    let mut idle: Vec<(f64, &Seat)> = look
        .idle()
        .into_iter()
        .filter(|(_, s)| s.group != target.group)
        .filter(|(since, _)| look.now - since >= dwell)
        .filter(|(since, s)| may_give(*since, s))
        .collect();
    idle.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (since, s) = idle.first()?;
    Some(Decision::Idle {
        unit: s.unit.clone(),
        secs: (look.now - since) as u64,
        to: target.unit.clone(),
    })
}

/// With the demand: a seat moves only to a repository with more jobs queued than idle runners
/// online, from an idle runner whose repository does not need it (nothing queued, or more idle
/// runners than queued jobs). With nothing queued anywhere, seats stay where they are. A runner
/// of a repository whose queue is unknown gives its seat up too, but only once it has been idle
/// for a turn (`dwell`), and after those that are known to have nothing queued.
pub fn by_demand(
    look: &Look,
    need: &Fresh<BTreeMap<String, Need>>,
    dwell: f64,
) -> Option<Decision> {
    let queued = |g: &str| need.get(g).map_or(0, |n| n.queued);
    let order = ranked(look.waiters, look.holders, Some(need));
    let group_of = |u: &str| {
        look.waiters
            .iter()
            .find(|s| s.unit == u)
            .map(|s| s.group.clone())
    };
    let (target, tg) = order.iter().find_map(|u| {
        let g = group_of(u)?;
        (queued(&g) as usize > look.idle_of(&g)).then(|| (u.clone(), g))
    })?;
    let unknown = |g: &str| need.get(g).is_some_and(|n| n.unknown);
    let mut idle: Vec<((bool, bool), f64, &Seat)> = look
        .idle()
        .into_iter()
        .filter(|(_, s)| s.group != tg)
        .filter(|(since, s)| look.now - since >= least_idle(Some(need), &s.group, dwell))
        .filter(|(_, s)| look.idle_of(&s.group) > queued(&s.group) as usize)
        .filter(|(since, s)| !handing(look.now, *since, need.get(&s.group)))
        .map(|(since, s)| ((queued(&s.group) > 0, unknown(&s.group)), since, s))
        .collect();
    idle.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let (_, _, s) = idle.first()?;
    Some(Decision::Demand {
        unit: s.unit.clone(),
        to: target,
        queued: queued(&tg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: &str) -> String {
        format!("actions.runner.lab-{x}.service")
    }

    fn seat(x: &str, since: f64) -> Seat {
        let group = format!(
            "actions.runner.lab-{}",
            x.rsplit_once('-').map_or(x, |(g, _)| g)
        );
        Seat {
            unit: s(x),
            group,
            since,
        }
    }

    struct Case {
        waiters: Vec<Seat>,
        holders: Vec<Seat>,
        started: BTreeSet<String>,
        busy: BTreeSet<String>,
        last_busy: BTreeMap<String, f64>,
        offline: BTreeMap<String, u64>,
    }

    impl Case {
        fn look(&self, now: f64) -> Look<'_> {
            Look {
                waiters: &self.waiters,
                holders: &self.holders,
                started: &self.started,
                busy: &self.busy,
                last_busy: &self.last_busy,
                now,
                offline: &self.offline,
            }
        }
    }

    /// Three repositories, one runner of each online (a-1, b-1, c-1), the others waiting.
    fn case() -> Case {
        let holders = vec![seat("a-1", 0.0), seat("b-1", 0.0), seat("c-1", 0.0)];
        let waiters = vec![seat("a-2", 1.0), seat("b-2", 2.0), seat("c-2", 3.0)];
        let started = holders.iter().map(|h| h.unit.clone()).collect();
        Case {
            waiters,
            holders,
            started,
            busy: BTreeSet::new(),
            last_busy: BTreeMap::new(),
            offline: BTreeMap::new(),
        }
    }

    fn need(v: &[(&str, u32)]) -> BTreeMap<String, Need> {
        v.iter()
            .map(|(g, q)| {
                (
                    format!("actions.runner.lab-{g}"),
                    Need {
                        queued: *q,
                        oldest: 5,
                        other_labels: 0,
                        names: vec![],
                        jobs: vec![],
                        unknown: false,
                    },
                )
            })
            .collect()
    }

    /// The demand as fresh as scout's newest answer.
    fn f(n: &BTreeMap<String, Need>) -> Fresh<BTreeMap<String, Need>> {
        crate::fresh::classify(Some((n.clone(), 0)), 0)
            .fresh()
            .unwrap_or_else(|| unreachable!())
    }

    fn pick(c: &Case, n: Option<&BTreeMap<String, Need>>, now: f64) -> Option<String> {
        decide(&c.look(now), 3, n.map(f).as_ref(), 30.0).map(|d| d.unit().to_string())
    }

    #[test]
    fn nothing_queued_keeps_the_seats() {
        let mut c = case();
        assert_eq!(pick(&c, Some(&need(&[])), 100.0), None);
        // without the demand, a busy repository looks like it has more jobs: turns move a seat
        c.busy.insert(s("a-1"));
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

    /// `n` with the queue of `g` unknown.
    fn unseen_in(mut n: BTreeMap<String, Need>, g: &str) -> BTreeMap<String, Need> {
        n.insert(
            format!("actions.runner.lab-{g}"),
            Need {
                unknown: true,
                ..Need::default()
            },
        );
        n
    }

    #[test]
    fn a_repository_whose_queue_is_unknown_takes_no_seat_from_a_queued_job() {
        let mut c = case();
        c.busy.insert(s("a-1"));
        // a has jobs queued, b's queue is unknown: c, known to be quiet, gives its seat first
        let n = unseen_in(need(&[("a", 2), ("c", 0)]), "b");
        assert_eq!(pick(&c, Some(&n), 100.0), Some(s("c-1")));
        // with c busy it is b's, after a turn's time and not after MIN_HOLD
        c.busy.insert(s("c-1"));
        assert_eq!(pick(&c, Some(&n), 20.0), None);
        assert_eq!(pick(&c, Some(&n), 100.0), Some(s("b-1")));
    }

    #[test]
    fn a_repository_whose_queue_is_unknown_gets_turns_and_the_others_do_not() {
        let mut c = case();
        // d has no runner online, and nobody sees what waits for it; nothing else is queued
        c.waiters.push(seat("d-1", 4.0));
        let n = unseen_in(need(&[("a", 0), ("b", 0), ("c", 0)]), "d");
        assert_eq!(pick(&c, Some(&n), 100.0), None);
        let d = decide(&c.look(400.0), 3, Some(&f(&n)), 30.0);
        assert_eq!(d.as_ref().and_then(Decision::to), Some(s("d-1").as_str()));
        // the same host with d known to be quiet: every seat stays
        assert_eq!(
            pick(
                &c,
                Some(&need(&[("a", 0), ("b", 0), ("c", 0), ("d", 0)])),
                400.0
            ),
            None
        );
        // the seats of runners that queued jobs need stay
        let n = unseen_in(need(&[("a", 1), ("b", 1), ("c", 1)]), "d");
        assert_eq!(pick(&c, Some(&n), 400.0), None);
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
        c.holders = vec![seat("a-1", 0.0), seat("b-1", 95.0), seat("c-1", 95.0)];
        let n = need(&[("a", 2)]);
        assert_eq!(pick(&c, Some(&n), 100.0), None);
        assert!(pick(&c, Some(&n), 106.0).is_some());
    }

    #[test]
    fn a_job_queued_just_now_may_go_to_any_idle_runner_of_its_repository() {
        // a-1 has been idle since 0; a job of a was queued 10 s ago: GitHub may be handing it to
        // a-1, which keeps its seat although it came online long ago
        let mut c = case();
        c.holders = vec![seat("a-1", 0.0), seat("b-1", 0.0)];
        let mut n = need(&[("a", 1)]);
        if let Some(x) = n.values_mut().next() {
            x.jobs = vec![Queued {
                url: s("https://github.com/o/a/actions/runs/1/job/2"),
                waited: 10,
            }];
        }
        let d = decide(&c.look(1000.0), 1, Some(&f(&n)), 30.0);
        assert_eq!(d.as_ref().map(|d| d.unit().to_string()), Some(s("b-1")));
        assert!(handing(1000.0, 0.0, n.values().next()));
        // once the job has waited HANDOFF, a-1 is no longer kept for it
        if let Some(x) = n.values_mut().next() {
            x.jobs[0].waited = HANDOFF as u64;
        }
        assert!(!handing(1000.0, 0.0, n.values().next()));
        // nothing queued: nothing is being handed
        assert!(!handing(1000.0, 999.0, None));
    }

    #[test]
    fn a_runner_github_may_be_handing_a_job_to_keeps_its_seat() {
        // the limit came down to 2; b-1 came online at 50 s and a job of b is queued: GitHub may
        // be handing it to b-1, so a-1 (online since 0, nothing queued for a) gives its seat up
        let mut c = case();
        c.holders = vec![seat("a-1", 0.0), seat("b-1", 50.0)];
        let n = need(&[("b", 1)]);
        let d = decide(&c.look(100.0), 1, Some(&f(&n)), 30.0);
        assert_eq!(d.as_ref().map(|d| d.unit().to_string()), Some(s("a-1")));
        // both may be handed a job: neither gives its seat up until HANDOFF has passed
        let n = need(&[("a", 1), ("b", 1)]);
        c.holders = vec![seat("a-1", 40.0), seat("b-1", 50.0)];
        assert_eq!(decide(&c.look(100.0), 1, Some(&f(&n)), 30.0), None);
        let later = 40.0 + HANDOFF;
        assert_eq!(
            decide(&c.look(later), 1, Some(&f(&n)), 30.0).map(|d| d.unit().to_string()),
            Some(s("a-1"))
        );
        // a runner that just ended a job counts from then
        c.holders = vec![seat("a-1", 0.0), seat("b-1", 0.0)];
        c.last_busy.insert(s("a-1"), 290.0);
        c.last_busy.insert(s("b-1"), 295.0);
        assert_eq!(decide(&c.look(300.0), 1, Some(&f(&n)), 30.0), None);
    }

    #[test]
    fn with_free_seats_held_back_an_idle_runner_without_demand_gives_its_seat_to_queued_jobs() {
        // a-1 runs a heavy job, a-2 is idle with nothing of a queued; b has jobs queued and its
        // runners wait, the free seats held back for memory: a-2's seat goes to b
        let mut c = case();
        c.holders = vec![seat("a-1", 0.0), seat("a-3", 0.0)];
        c.started = c.holders.iter().map(|h| h.unit.clone()).collect();
        c.busy.insert(s("a-1"));
        c.waiters = vec![seat("b-1", 1.0), seat("b-2", 2.0)];
        let n = need(&[("b", 2)]);
        let d = held_back(&c.look(1000.0), Some(&f(&n)), 30.0);
        assert!(
            matches!(&d, Some(Decision::Demand { unit, to, queued: 2 }) if *unit == s("a-3") && *to == s("b-1")),
            "{d:?}"
        );
        // a job of a is queued too: a-3 may take it, so it keeps its seat
        let n = need(&[("a", 1), ("b", 2)]);
        assert_eq!(held_back(&c.look(1000.0), Some(&f(&n)), 30.0), None);
        // without the demand nothing moves
        assert_eq!(held_back(&c.look(1000.0), None, 30.0), None);
    }

    #[test]
    fn a_seat_for_demand_is_not_taken_from_a_runner_being_handed_a_job() {
        let mut c = case();
        c.busy.insert(s("a-1"));
        // b has 1 queued and 2 idle runners online, one of them online for 5 s only (b-1 for long)
        c.holders = vec![seat("a-1", 0.0), seat("b-1", 0.0), seat("b-3", 995.0)];
        c.started.insert(s("b-3"));
        let n = need(&[("a", 2), ("b", 1)]);
        assert_eq!(pick(&c, Some(&n), 1000.0), Some(s("b-1")));
        // both came online moments ago: GitHub may hand the job to either; nothing moves yet
        c.holders = vec![seat("a-1", 0.0), seat("b-1", 990.0), seat("b-3", 995.0)];
        assert_eq!(pick(&c, Some(&n), 1000.0), None);
    }

    #[test]
    fn turns_wait_for_the_dwell_time() {
        let mut c = case();
        c.busy.insert(s("a-1"));
        assert_eq!(pick(&c, None, 29.0), None);
        let d = decide(&c.look(31.0), 3, None, 30.0);
        assert!(
            matches!(&d, Some(Decision::Idle { secs: 31, to, .. }) if *to == s("a-2")),
            "{d:?}"
        );
    }

    #[test]
    fn turns_leave_quiet_repositories_alone_until_their_discovery_turn() {
        // every runner online is idle: no repository looks busy, and every one has a runner
        // online, so no seat moves however long they wait
        let c = case();
        assert_eq!(pick(&c, None, 10_000.0), None);
        // c has no runner online: after DISCOVERY seconds of waiting it gets a turn
        let mut c = case();
        c.holders.retain(|h| h.unit != s("c-1"));
        c.holders.push(seat("a-3", 0.0));
        c.started = c.holders.iter().map(|h| h.unit.clone()).collect();
        assert_eq!(pick(&c, None, 3.0 + DISCOVERY - 1.0), None);
        let d = decide(&c.look(3.0 + DISCOVERY), 3, None, 30.0);
        assert!(
            matches!(&d, Some(Decision::Idle { to, .. }) if *to == s("c-2")),
            "{d:?}"
        );
    }

    #[test]
    fn a_turn_names_the_runner_it_is_for() {
        let mut c = case();
        c.busy.insert(s("a-1"));
        let d = decide(&c.look(100.0), 3, None, 30.0);
        assert_eq!(d.as_ref().and_then(Decision::to), Some(s("a-2").as_str()));
        let shed = decide(&c.look(100.0), 2, None, 30.0);
        assert_eq!(shed.as_ref().and_then(Decision::to), None);
    }

    #[test]
    fn a_lowered_limit_sheds_the_runner_idle_longest_and_never_a_busy_one() {
        let mut c = case();
        c.last_busy.insert(s("a-1"), 50.0);
        c.last_busy.insert(s("b-1"), 20.0);
        c.last_busy.insert(s("c-1"), 40.0);
        let d = decide(&c.look(100.0), 2, None, 30.0);
        assert_eq!(
            d,
            Some(Decision::Shed {
                unit: s("b-1"),
                held: 3,
                limit: 2
            })
        );
        // every runner has a job: nobody is shed now
        c.busy = c.holders.iter().map(|h| h.unit.clone()).collect();
        assert_eq!(decide(&c.look(100.0), 1, None, 30.0), None);
    }

    #[test]
    fn free_seats_or_no_waiters_move_nothing() {
        let mut c = case();
        assert_eq!(decide(&c.look(100.0), 4, None, 30.0), None);
        c.waiters.clear();
        assert_eq!(decide(&c.look(100.0), 3, None, 30.0), None);
    }

    #[test]
    fn ranking_prefers_repositories_without_a_runner_online() {
        let h = vec![seat("a-1", 1.0), seat("a-2", 2.0)];
        let w = vec![seat("a-3", 3.0), seat("b-1", 9.0), seat("c-1", 5.0)];
        assert_eq!(ranked(&w, &h, None), vec![s("c-1"), s("b-1"), s("a-3")]);
        // jobs wait for a: it goes first although it has runners online
        let mut d = need(&[("a", 2)]);
        d.insert("actions.runner.lab-b".into(), Need::default());
        if let Some(n) = d.get_mut("actions.runner.lab-a") {
            n.oldest = 30;
        }
        assert_eq!(
            ranked(&w, &h, Some(&f(&d))),
            vec![s("a-3"), s("c-1"), s("b-1")]
        );
    }

    #[test]
    fn the_reasons_read_as_before() {
        let d = Decision::Demand {
            unit: s("b-1"),
            to: s("a-2"),
            queued: 2,
        };
        assert_eq!(
            format!("{d}"),
            format!(
                "gave its seat to {}: 2 job(s) queued for that repository and none waiting for this runner; it waits for its next turn",
                s("a-2")
            )
        );
    }

    #[test]
    fn a_runner_offline_for_a_week_gets_a_seat_from_an_idle_one() {
        let mut c = case();
        // b-2 has been offline 8 days, c-2 never seen; a-1 idle longest
        c.offline.insert(s("b-2"), 8 * 86400);
        c.offline.insert(s("c-2"), u64::MAX);
        c.offline.insert(s("a-2"), 86400);
        c.last_busy.insert(s("b-1"), 50.0);
        c.last_busy.insert(s("c-1"), 60.0);
        let d = decide(&c.look(100.0), 3, None, 30.0);
        assert_eq!(
            d,
            Some(Decision::Keepalive {
                unit: s("a-1"),
                to: s("c-2"),
                days: None
            })
        );
        // with nothing queued anywhere: the keepalive still moves a seat
        let quiet = need(&[("a", 0), ("b", 0), ("c", 0)]);
        assert!(matches!(
            decide(&c.look(100.0), 3, Some(&f(&quiet)), 30.0),
            Some(Decision::Keepalive { .. })
        ));
        // never from a busy runner, and not from a repository whose jobs need its runner
        c.busy = c.started.clone();
        assert_eq!(decide(&c.look(100.0), 3, None, 30.0), None);
        c.busy.clear();
        let wanted = need(&[("a", 1), ("b", 1), ("c", 1)]);
        assert_eq!(keepalive(&c.look(100.0), Some(&f(&wanted)), 30.0), None);
        // under a week: nothing
        c.offline.clear();
        c.offline.insert(s("b-2"), KEEPALIVE - 1);
        assert_eq!(keepalive(&c.look(100.0), None, 30.0), None);
    }

    #[test]
    fn the_keepalive_says_why() {
        let d = Decision::Keepalive {
            unit: s("a-1"),
            to: s("b-2"),
            days: Some(8),
        };
        assert!(format!("{d}").contains(
            "has not been online for 8 days (GitHub removes a runner after 14 days offline)"
        ));
    }
}
