//! Disk space: a job is refused by its job-started hook below the host's `min-free-gib`, after
//! its runner went online and GitHub handed it the job. So a runner goes online only while the
//! disk under the runners' root has that much free (admission); the hook stays as the last check.

/// GiB.
const GIB: u64 = 1 << 30;

/// The least `min-free-gib` may be set to.
pub const MIN_FREE_FLOOR_GIB: u64 = 1;

/// `min-free-gib = auto`: a tenth of the file system the runners work on, 10 GiB at least and
/// 50 GiB at most. `total`: its size in bytes; None (it cannot be read): 20 GiB.
pub fn auto_min_free_gib(total: Option<u64>) -> u64 {
    total.map_or(20, |t| (t / 10 / GIB).clamp(10, 50))
}

/// The minimum of this host: the number set (the floor at least), or the automatic one.
pub fn min_free_gib(set: Option<u64>, total: Option<u64>) -> u64 {
    set.map_or_else(|| auto_min_free_gib(total), |n| n.max(MIN_FREE_FLOOR_GIB))
}

/// May another runner go online with `free` bytes free under the runners' root and a minimum of
/// `min_gib` GiB? The error says why not, for runyard-master's journal.
pub fn admit(free: u64, min_gib: u64) -> Result<(), String> {
    if free >= min_gib.saturating_mul(GIB) {
        return Ok(());
    }
    Err(format!(
        "disk: {} GiB free under the runners' root, less than min-free-gib ({min_gib} GiB) that a job needs to start; the daily cleanup (now: sudo runyard host cleanup) and finished jobs free space",
        free / GIB
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_goes_online_only_with_the_space_a_job_needs() {
        assert_eq!(admit(20 * GIB, 20), Ok(()));
        let e = admit(20 * GIB - 1, 20).unwrap_err();
        assert!(e.starts_with("disk: 19 GiB free"), "{e}");
        assert_eq!(admit(0, 0), Ok(()));
        assert!(admit(u64::MAX - 1, u64::MAX).is_err());
    }

    #[test]
    fn the_automatic_minimum_follows_the_size_of_the_disk() {
        // a tenth, between 10 and 50 GiB
        assert_eq!(auto_min_free_gib(Some(32 * GIB)), 10);
        assert_eq!(auto_min_free_gib(Some(234 * GIB)), 23);
        assert_eq!(auto_min_free_gib(Some(4000 * GIB)), 50);
        // size not known: what every host had before
        assert_eq!(auto_min_free_gib(None), 20);
        // a number set is taken, never below the floor
        assert_eq!(min_free_gib(Some(30), Some(234 * GIB)), 30);
        assert_eq!(min_free_gib(Some(0), Some(234 * GIB)), MIN_FREE_FLOOR_GIB);
        assert_eq!(min_free_gib(None, Some(234 * GIB)), 23);
    }
}
