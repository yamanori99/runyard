//! runyard-observe: what runs on the host, and what each job did. It looks every 2 s at the runner
//! units (their jobs, their memory), runyard.slice's CPU pressure and the memory and disk left, and
//! writes the look with its time for runyard-master (look.rs). runyard-master gives a seat only on
//! a look that is fresh: when this process stops or hangs, no runner goes online, and the jobs
//! that run go on. It also keeps what each job did: how heavy it was (job_sizes.rs) and its series
//! (series.rs). It changes nothing on the host apart from these records.

pub mod footprint;
pub mod inventory;
pub mod look;
pub mod series;

use crate::host::master::demand::now_epoch;
use crate::host::master::{job_sizes, seats, share};
use crate::host::{Out, Paths};
use crate::sys;
use look::Observation;
use std::collections::BTreeMap;
use std::fs;

/// What the loop remembers between looks.
#[derive(Default)]
pub struct Observe {
    /// The jobs running now, to learn how heavy they are (job_sizes.rs).
    running: BTreeMap<String, job_sizes::Running>,
}

/// One look: written for runyard-master, and the jobs learned from.
pub fn step(p: &Paths, t: &mut Observe, out: &mut dyn Out) {
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let active: Vec<String> = seats::unit_states()
        .into_iter()
        .filter(|(_, st)| st == "active")
        .map(|(u, _)| u)
        .collect();
    let tuning = crate::config::tuning(&conf);
    let seen = Observation::take(
        &active,
        std::path::Path::new(&conf.runner_root()),
        tuning.memory_stop_pressure,
    );
    let _ = fs::create_dir_all(seats::dir());
    if let Err(e) = look::save(&look::path(), &seen) {
        out.line(&format!("could not write {}: {e}", look::path().display()));
    }
    learn(p, t, &seen, share::of_host(&conf).budget, &tuning, out);
}

/// What runyard-master is told a job needs is written by this process: one written before it
/// started, for a job that has ended since, is taken back.
fn forget_ended(seen: &Observation) {
    let Ok(rd) = fs::read_dir(seats::dir()) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(u) = name
            .strip_prefix("expect.")
            .or_else(|| name.strip_prefix("name."))
            .or_else(|| name.strip_prefix("run."))
            && !seen.busy(u)
        {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn learn(
    p: &Paths,
    t: &mut Observe,
    seen: &Observation,
    budget: Option<u64>,
    tuning: &runyard_scheduler::tuning::Tuning,
    out: &mut dyn Out,
) {
    let mut book: Option<job_sizes::Book> = None;
    let mut changed = false;
    for (u, s) in &seen.units {
        let current = s.working_set.unwrap_or(0);
        if s.busy {
            // the run its job-started hook noted, for runyard-scout to find the job (job_link.rs)
            crate::host::clerk::job_link::note_run(u);
            let r = t.running.entry(u.clone()).or_insert_with(|| {
                let job = job_sizes::running_job(u);
                if let Some(j) = &job {
                    job_sizes::write_name(u, j);
                }
                let key = job.map(|j| job_sizes::key(u, &j));
                let b = book.get_or_insert_with(|| job_sizes::load(&p.var_lib));
                // what it is counted to need until it shows its size: its record, the same job
                // under another name, its repository's most, or half the budget (job_sizes.rs)
                let (need, from) = match (key.as_deref(), budget) {
                    (Some(k), Some(bu)) => {
                        let (n, s) = job_sizes::estimate(b, k, bu, tuning);
                        (n, Some(s))
                    }
                    (Some(k), None) => (job_sizes::expected(b, k, tuning), None),
                    // the job's name could not be read: its repository's most, or half
                    (None, Some(bu)) => {
                        let (n, s) = job_sizes::estimate(b, &job_sizes::key(u, ""), bu, tuning);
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
                        need as f64 / share::GIB as f64,
                        from.map_or("its record".to_string(), |s| s.describe())
                    ));
                }
                job_sizes::Running {
                    key,
                    peak: 0,
                    series: series::Series::new(crate::host::uptime()),
                }
            });
            r.peak = r.peak.max(current);
            let now = crate::host::uptime();
            if r.series.due(now)
                && let Some(l) = share::unit_cgroup(u).and_then(|d| series::look(&d))
            {
                r.series.add(now, l);
            }
        }
    }
    let ended: Vec<String> = t
        .running
        .keys()
        .filter(|u| !seen.busy(u))
        .cloned()
        .collect();
    for u in ended {
        let _ = fs::remove_file(job_sizes::expect_file(&u));
        let _ = fs::remove_file(job_sizes::name_file(&u));
        let _ = fs::remove_file(crate::host::clerk::job_link::run_file(&u));
        crate::host::clerk::job_link::forget(&u);
        if let Some(r) = t.running.remove(&u)
            && let Some(k) = r.key
            && r.peak > 0
        {
            if let Err(e) = series::keep(&p.var_lib, &k, now_epoch(), &r.series) {
                out.line(&format!("{u}: its job's series could not be kept: {e}"));
            }
            let b = book.get_or_insert_with(|| job_sizes::load(&p.var_lib));
            job_sizes::record(
                b,
                &k,
                r.peak,
                now_epoch().max(0) as u64,
                tuning.job_size_runs,
            );
            changed = true;
            out.line(&format!(
                "{u}: {} used up to {:.1} GiB; kept for its next runs",
                k.split_once('\t').map_or(k.as_str(), |x| x.1),
                r.peak as f64 / share::GIB as f64
            ));
        }
    }
    if changed && let Some(b) = &book {
        job_sizes::save(&p.var_lib, b);
    }
}

/// runyard-observe.service: look every 2 s.
pub fn main(once: bool) -> i32 {
    crate::host::guard_signals();
    let p = Paths::get();
    let poll = crate::host::secs_or("RUNYARD_OBSERVE_POLL", 2.0);
    let mut out = crate::host::update::timers::Prefixed("runyard-observe: ");
    let mut t = Observe::default();
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    let mut first = true;
    loop {
        step(&p, &mut t, &mut out);
        if first {
            if let Some(seen) = look::load(&look::path()) {
                forget_ended(&seen);
            }
            first = false;
        }
        let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
        if once || !crate::host::nap(poll) {
            break;
        }
    }
    0
}
