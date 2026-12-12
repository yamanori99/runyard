//! How many threads a job's tools use by default (0.18).
//!
//! Julia, OpenBLAS, OpenMP, Rayon and CMake each start one thread per logical CPU unless told
//! otherwise, so jobs running side by side overcommit the CPU many times over. CPU time is still
//! shared fairly by weight (CPUWeight); the default only keeps each job from running far more
//! threads than its part of the CPU. A workflow that sets a value in `env:` keeps its own.

/// The default for a runner going online: the logical CPUs divided by the jobs expected to run at
/// once (those online with this one, but at least half the job slots, as more are likely to come),
/// rounded up, between 1 and the CPUs.
pub fn threads(cpus: u32, online: u32, slots: u32) -> u32 {
    let cpus = cpus.max(1);
    let expect = online.max(slots.div_ceil(2)).max(1);
    cpus.div_ceil(expect).clamp(1, cpus)
}

/// The environment variables that carry the default, and their values for `n`.
pub fn environment(n: u32) -> Vec<(&'static str, String)> {
    [
        "JULIA_NUM_THREADS",
        "JULIA_CPU_THREADS",
        "JULIA_NUM_PRECOMPILE_TASKS",
        "OPENBLAS_NUM_THREADS",
        "OMP_NUM_THREADS",
        "MKL_NUM_THREADS",
        "RAYON_NUM_THREADS",
        "CMAKE_BUILD_PARALLEL_LEVEL",
        "RUNYARD_THREADS",
    ]
    .into_iter()
    .map(|k| (k, n.to_string()))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divided_by_the_jobs_expected() {
        // 8 logical CPUs, 3 slots: at least 2 jobs are expected
        assert_eq!(threads(8, 1, 3), 4);
        assert_eq!(threads(8, 2, 3), 4);
        assert_eq!(threads(8, 3, 3), 3);
        // one slot: the whole machine
        assert_eq!(threads(8, 1, 1), 8);
        // no limit on jobs (0 slots) and nothing known: the whole machine
        assert_eq!(threads(8, 0, 0), 8);
        // never 0, never more than the CPUs
        assert_eq!(threads(2, 16, 16), 1);
        assert_eq!(threads(0, 1, 1), 1);
    }

    #[test]
    fn environment_names() {
        let e = environment(3);
        assert!(e.contains(&("JULIA_NUM_THREADS", "3".to_string())));
        assert!(e.iter().all(|(_, v)| v == "3"));
    }
}
