//! Seats: a runner is online on GitHub only while it has a free job slot.
//!
//! GitHub hands a job to any idle online runner whose labels match, and several at the same moment
//! when jobs come in a burst; it does not know this host's limit on concurrent jobs. A runner that
//! takes a job without a free slot makes the job wait on this host, and the wait counts against the
//! job's timeout. So the number of runners that are online never exceeds the limit:
//!
//! - Every runner unit runs `host seat-wait %n` before the runner starts (ExecStartPre, as root,
//!   from the drop-in). It returns once the unit holds one of the `limit` seats; until then the unit
//!   is "activating" and the runner is offline: GitHub keeps the repository's jobs queued, or sends
//!   them to another host. Each path that starts a runner (boot, add, start, an update's restore)
//!   goes through it.
//! - A runner holding a seat has a job slot whenever it takes a job, because every online runner
//!   holds a seat and there are as many seats as slots.
//! - Seats go to the waiting runners first come, first served, but a repository with fewer runners
//!   online goes before one with more. While runners wait, one that has been idle for a while gives
//!   its seat up and queues again (the balancer, balance.rs), so the repositories take turns.
//!
//! State in /run/lab-runner-seats (tmpfs, empty after a reboot): `seat.<unit>` (claimed, uptime),
//! `wait.<unit>` (waiting since, uptime), `.lock`. A seat or a wait whose unit is no longer starting
//! or running is stale and dropped.

use super::{Paths, say};
use crate::sys;
use std::collections::BTreeMap;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub fn dir() -> PathBuf {
    PathBuf::from(
        super::test_env("LAB_RUNNER_SEAT_DIR").unwrap_or_else(|| "/run/lab-runner-seats".into()),
    )
}

/// The runners' ActiveState: active, activating (waiting for a seat, or starting), ...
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
/// (actions.runner.lab-br-analysis-2.service -> actions.runner.lab-br-analysis,
/// runyard-runner@o.r.2.service -> runyard-runner@o.r).
pub fn group(unit: &str) -> String {
    let u = unit.strip_suffix(".service").unwrap_or(unit);
    if crate::instance::is_template_unit(unit) {
        return match u.rsplit_once('.') {
            Some((head, _)) => head.to_string(),
            None => u.to_string(),
        };
    }
    match u.rsplit_once('-') {
        Some((head, n)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => {
            head.to_string()
        }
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

/// Runners waiting for a seat: (unit, waiting since), for units still starting.
pub fn waiters(d: &Path, states: &BTreeMap<String, String>) -> Vec<(String, f64)> {
    read_list(d, "wait.")
        .into_iter()
        .filter(|(u, _)| states.get(u).map(String::as_str) == Some("activating"))
        .collect()
}

/// The waiters in the order they get seats. When the demand is known (demand.rs), a repository
/// with jobs queued for its runners goes first (the longest wait first); then fewer
/// runners of the same repository online; then first come, first served.
pub fn ranked(
    waiters: &[(String, f64)],
    holders: &[(String, f64)],
    demand: Option<&BTreeMap<String, super::demand::Need>>,
) -> Vec<String> {
    let online = |g: &str| holders.iter().filter(|(h, _)| group(h) == g).count();
    let mut w: Vec<(bool, u64, usize, f64, String)> = waiters
        .iter()
        .map(|(u, t)| {
            let g = group(u);
            let on = online(&g);
            let (wants, oldest) = match demand.and_then(|d| d.get(&g)) {
                Some(n) if n.queued > 0 => (true, n.oldest),
                _ => (false, 0),
            };
            (!wants, u64::MAX - oldest, on, *t, u.clone())
        })
        .collect();
    w.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.total_cmp(&b.3))
            .then(a.4.cmp(&b.4))
    });
    w.into_iter().map(|x| x.4).collect()
}

/// The fresh demand from the balancer's last look, if any.
pub fn current_demand() -> Option<BTreeMap<String, super::demand::Need>> {
    let st = super::demand::load(&super::demand::state_path())?;
    st.fresh(super::demand::now_epoch()).cloned()
}

/// Drop seats and waits of units that are no longer starting or running.
fn drop_stale(d: &Path, states: &BTreeMap<String, String>, me: &str) {
    for (u, _) in read_list(d, "seat.") {
        if u != me && !running(states.get(&u)) {
            let _ = fs::remove_file(d.join(format!("seat.{u}")));
        }
    }
    for (u, _) in read_list(d, "wait.") {
        if u != me && states.get(&u).map(String::as_str) != Some("activating") {
            let _ = fs::remove_file(d.join(format!("wait.{u}")));
        }
    }
}

pub struct SeatLock(#[allow(dead_code)] fs::File);

pub fn lock(d: &Path) -> Option<SeatLock> {
    let _ = super::mkdir_mode(d, 0o755);
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(d.join(".lock"))
        .ok()?;
    // SAFETY: flock on a descriptor we own; released when the file is dropped.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0).then_some(SeatLock(f))
}

/// Give up a seat (the unit is stopped for a turn, or removed).
pub fn release(d: &Path, unit: &str) {
    let _ = fs::remove_file(d.join(format!("seat.{unit}")));
}

/// `host seat-wait UNIT`: the runner unit's ExecStartPre. Returns 0 once the unit holds a seat;
/// 1 when the unit is stopped while it waits.
pub fn wait(unit: &str) -> i32 {
    if !crate::instance::is_runner_unit(unit) {
        eprintln!("runyard: seat-wait: not a runner unit: {unit}");
        return 2;
    }
    super::guard_signals();
    let p = Paths::get();
    let d = dir();
    let poll = super::secs_or("LAB_RUNNER_SEAT_POLL", 1.0);
    let mine_seat = d.join(format!("seat.{unit}"));
    let mine_wait = d.join(format!("wait.{unit}"));
    {
        let _l = lock(&d);
        // a seat left from this unit's previous run is not kept: it queues again
        let _ = fs::remove_file(&mine_seat);
        let _ = super::write_atomic(
            &mine_wait,
            format!("{:.3}\n", super::uptime()).as_bytes(),
            0o644,
        );
    }
    // The limits of a job, already while the unit waits: they are set again when it takes its
    // seat (the settings may change meanwhile), but a waiting unit then never shows the limit of
    // the unit file, which reads as if nothing were divided.
    {
        let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
        let _ = super::share::apply(unit, &conf);
    }
    let mut told = false;
    loop {
        {
            let _l = lock(&d);
            let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
            let states = unit_states();
            drop_stale(&d, &states, unit);
            let claim = match super::balance::enabled(&conf) {
                None => true,
                Some(_) if super::balance::maintenance(&p) => false,
                Some(limit) => {
                    let h = holders(&d, &states);
                    let free = (limit as usize).saturating_sub(h.len());
                    let mut w = waiters(&d, &states);
                    if !w.iter().any(|(u, _)| u == unit) {
                        // this unit's own state may lag behind; it is waiting all the same
                        w.push((unit.to_string(), super::uptime()));
                    }
                    let order = ranked(&w, &h, current_demand().as_ref());
                    let rank = order.iter().position(|u| u == unit).unwrap_or(usize::MAX);
                    if rank < free {
                        true
                    } else {
                        if !told {
                            say(&format!(
                                "waiting offline for a free job slot: {} of {limit} runners of this host are online ({}). GitHub keeps this repository's jobs queued, or gives them to another host, meanwhile.",
                                h.len(),
                                h.iter().map(|x| x.0.as_str()).collect::<Vec<_>>().join(" ")
                            ));
                            told = true;
                        }
                        false
                    }
                }
            };
            if claim {
                let _ = fs::remove_file(&mine_wait);
                let _ = super::write_atomic(
                    &mine_seat,
                    format!("{:.3}\n", super::uptime()).as_bytes(),
                    0o644,
                );
                if told {
                    say("a job slot is free: going online");
                }
                // what a job of this runner may use of the host (share.rs)
                match super::share::apply(unit, &conf) {
                    Ok(s) => say(&format!("a job here gets: {}", super::share::describe(&s))),
                    Err(e) => say(&format!(
                        "could not set the limits of a job ({e}); the limit of the unit file holds"
                    )),
                }
                return 0;
            }
        }
        if !super::nap(poll) {
            let _l = lock(&d);
            let _ = fs::remove_file(&mine_wait);
            return 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups() {
        assert_eq!(
            group("actions.runner.lab-br-analysis-2.service"),
            "actions.runner.lab-br-analysis"
        );
        assert_eq!(
            group("runyard-runner@example.paper-2026.3.service"),
            "runyard-runner@example.paper-2026"
        );
        assert_eq!(
            group("actions.runner.o-r.node-alpha-paper.service"),
            "actions.runner.o-r.node-alpha-paper"
        );
    }

    #[test]
    fn ranking_prefers_repositories_without_a_runner_online() {
        let h = vec![
            ("actions.runner.lab-a-1.service".to_string(), 1.0),
            ("actions.runner.lab-a-2.service".to_string(), 2.0),
        ];
        let w = vec![
            ("actions.runner.lab-a-3.service".to_string(), 3.0),
            ("actions.runner.lab-b-1.service".to_string(), 9.0),
            ("actions.runner.lab-c-1.service".to_string(), 5.0),
        ];
        assert_eq!(
            ranked(&w, &h, None),
            vec![
                "actions.runner.lab-c-1.service",
                "actions.runner.lab-b-1.service",
                "actions.runner.lab-a-3.service"
            ]
        );
        // jobs wait for a: it goes first although it has runners online
        let mut d = BTreeMap::new();
        d.insert(
            "actions.runner.lab-a".to_string(),
            super::super::demand::Need {
                queued: 2,
                oldest: 30,
                other_labels: 0,
            },
        );
        d.insert(
            "actions.runner.lab-b".to_string(),
            super::super::demand::Need::default(),
        );
        assert_eq!(
            ranked(&w, &h, Some(&d)),
            vec![
                "actions.runner.lab-a-3.service",
                "actions.runner.lab-c-1.service",
                "actions.runner.lab-b-1.service"
            ]
        );
    }
}
