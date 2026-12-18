//! The values the decisions depend on that a host may set (0.23).
//!
//! Each field is a setting of the host (`runyard config`, or `config` in the declaration): the
//! host reads its file and passes the values here, and [`Tuning::default`] is what a host that
//! sets none of them gets. A value is checked against its range before it is written, so that
//! nothing set here can take away what keeps the host up: the floors are in the settings' table
//! (src/config.rs) and in [`crate::memory::RESERVE_MIN`].
//!
//! The values that follow from GitHub's behaviour (how long a runner may stay away, how long a
//! job takes to be handed over) or from runyard's own needs (the room its services keep) are not
//! here: they are facts about something else, not choices of the host.

use crate::cpu;

#[derive(Debug, Clone, PartialEq)]
pub struct Tuning {
    /// What the host keeps for the OS, the runners' listeners and runyard (`memory-reserve`);
    /// None: [`crate::memory::reserve`] works it out from the host's memory.
    pub reserve: Option<u64>,
    /// What each job may put in swap (`swap-per-job`); None: a quarter of its share.
    pub swap_per_job: Option<u64>,
    /// Tasks (processes and threads) each runner may have (`tasks-per-job`).
    pub tasks_per_job: u64,
    /// How much more than its records a job with few runs is counted to need, in percent
    /// (`job-size-margin`).
    pub job_size_margin: u64,
    /// How many of a job's last runs its size is taken from (`job-size-runs`).
    pub job_size_runs: usize,
    /// What a job without any record is counted to need, in percent of the jobs' budget, at
    /// most (`job-size-prior`).
    pub job_size_prior: u64,
    /// The memory pressure (percent of time all the tasks of a job wait for memory, "full
    /// avg10") that counts as a job waiting for memory (`memory-stop-pressure`).
    pub memory_stop_pressure: f64,
    /// How long a job within its share must have waited for memory before the job furthest
    /// beyond its share is stopped (`memory-stop-after-seconds`).
    pub memory_stop_after: f64,
    /// When the CPU gate closes and opens (`cpu-gate-*`).
    pub cpu: cpu::Limits,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            reserve: None,
            swap_per_job: None,
            tasks_per_job: 4096,
            job_size_margin: 15,
            job_size_runs: 5,
            job_size_prior: 50,
            memory_stop_pressure: 10.0,
            memory_stop_after: 30.0,
            cpu: cpu::Limits::default(),
        }
    }
}
