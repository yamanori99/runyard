//! What runyard-observe saw at one look, for runyard-master: the runner units' jobs and memory,
//! the CPU pressure of runyard.slice, the memory and disk left on the host. It is written with the
//! time to /run/runyard-seats/observation.json. runyard-master gives a seat only on a look that
//! is fresh ([`Observation::fresh`]): one too old, or none, gives no seat.

use crate::host::master::{job_sizes, seats, share};
use runyard_scheduler::fresh::{self, Fresh};
use runyard_scheduler::memory::Job;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// A look older than this gives no seat (seconds). runyard-observe looks every 2 s.
pub const FRESH_SECS: i64 = 10;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    /// Unix seconds of the look.
    pub at: i64,
    /// runyard.slice's cpu.pressure, some avg60 (runyard_scheduler::cpu).
    pub cpu: Option<f64>,
    /// MemAvailable, in bytes.
    pub memory_available: Option<u64>,
    /// Free bytes where the runners work (the runner root's file system).
    pub disk_free: Option<u64>,
    /// The runner units running, by name.
    pub units: BTreeMap<String, Unit>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    /// A job runs in it (Runner.Worker is there).
    pub busy: bool,
    /// memory.current less inactive_file, in bytes.
    pub working_set: Option<u64>,
    /// memory.high in force, in bytes.
    pub high: Option<u64>,
    /// Its own tasks wait for memory.
    pub waiting: bool,
}

impl Observation {
    /// Look at the host now: the runner units `units`, and the runner root `root`. A unit
    /// waits for memory from `pressure` percent (the setting `memory-stop-pressure`).
    pub fn take(units: &[String], root: &Path, pressure: f64) -> Self {
        let units = units
            .iter()
            .filter_map(|u| {
                let d = share::unit_cgroup(u)?;
                Some((
                    u.clone(),
                    Unit {
                        busy: share::busy(&d),
                        working_set: share::working_set(&d),
                        high: share::read_bytes(&d.join("memory.high")),
                        waiting: share::waiting(&d, pressure),
                    },
                ))
            })
            .collect();
        Observation {
            at: crate::host::master::demand::now_epoch(),
            cpu: share::cpu_pressure(),
            memory_available: share::memory_available(),
            disk_free: crate::sys::disk_space(root).map(|(free, _)| free),
            units,
        }
    }

    /// This look, if it is fresh at `now` (Unix seconds): the only way a seat is given on it. A
    /// look from the future (the clock went back) is not taken either.
    pub fn fresh(self, now: i64) -> Option<Fresh<Observation>> {
        if now < self.at - 5 {
            return None;
        }
        let age = u64::try_from(now - self.at).unwrap_or(0);
        fresh::classify(Some((self, age)), FRESH_SECS as u64).fresh()
    }

    /// Does a job run in `unit`? (No: not running, or not seen.)
    pub fn busy(&self, unit: &str) -> bool {
        self.units.get(unit).is_some_and(|u| u.busy)
    }

    /// The memory of the runners `units` as M1 counts it: what each job is known to need, or,
    /// idle, the queued job it stands for (job_sizes.rs). A unit whose memory was not read is
    /// left out, as runyard-master did before.
    pub fn jobs(&self, units: &[String]) -> Vec<Job> {
        units
            .iter()
            .filter_map(|u| {
                let s = self.units.get(u)?;
                Some(Job {
                    unit: u.clone(),
                    current: s.working_set?,
                    high: s.high?,
                    busy: s.busy,
                    waiting: s.waiting,
                    expected: if s.busy {
                        job_sizes::read_expect(u)
                    } else {
                        job_sizes::read_queue(u)
                    },
                })
            })
            .collect()
    }
}

pub fn path() -> PathBuf {
    seats::dir().join("observation.json")
}

pub fn load(path: &Path) -> Option<Observation> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

pub fn save(path: &Path, o: &Observation) -> std::io::Result<()> {
    let t = serde_json::to_string(o).map_err(std::io::Error::other)?;
    crate::host::write_atomic(path, format!("{t}\n").as_bytes(), 0o644)
}

/// The last look, if it is fresh now; else why there is none, in words for the journal.
pub fn seen() -> Result<Fresh<Observation>, String> {
    let now = crate::host::master::demand::now_epoch();
    let last = load(&path());
    last.clone()
        .and_then(|o| o.fresh(now))
        .ok_or_else(|| why_not(last.as_ref(), now))
}

/// Why no seat is given without a fresh look, for the journal and status.
pub fn why_not(last: Option<&Observation>, now: i64) -> String {
    match last {
        None => {
            "observation: runyard-observe has written none (is runyard-observe.service running?)"
                .into()
        }
        Some(o) if now < o.at - 5 => format!(
            "observation: the last look is {} s ahead of the clock",
            o.at - now
        ),
        Some(o) => format!(
            "observation: the last look is {} s old (is runyard-observe.service running?)",
            now - o.at
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn seen(at: i64) -> Observation {
        Observation {
            at,
            cpu: Some(1.0),
            memory_available: Some(8 << 30),
            disk_free: Some(100 << 30),
            units: BTreeMap::from([(
                "u".to_string(),
                Unit {
                    busy: true,
                    working_set: Some(1 << 30),
                    high: Some(4 << 30),
                    waiting: false,
                },
            )]),
        }
    }

    #[test]
    fn a_look_is_written_and_read_back() {
        let d = std::env::temp_dir().join(format!("runyard-look-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("observation.json");
        save(&p, &seen(100)).unwrap();
        assert_eq!(load(&p), Some(seen(100)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_look_is_fresh_for_ten_seconds() {
        assert!(seen(100).fresh(110).is_some());
        assert!(seen(100).fresh(111).is_none());
        assert!(seen(100).fresh(95).is_some());
        assert!(seen(100).fresh(94).is_none());
        assert!(why_not(None, 0).contains("written none"));
        assert!(why_not(Some(&seen(100)), 130).contains("30 s old"));
    }

    proptest! {
        // a look is acted on only while it is at most FRESH_SECS old (and not from the future)
        #[test]
        fn only_a_fresh_look_is_acted_on(at in 0i64..100_000, now in 0i64..100_000) {
            let got = seen(at).fresh(now).is_some();
            prop_assert_eq!(got, now >= at - 5 && now - at <= FRESH_SECS);
        }
    }
}
