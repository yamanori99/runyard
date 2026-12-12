//! Disk space: a job is refused by its job-started hook below the host's `min-free-gib`, after
//! its runner went online and GitHub handed it the job. So a runner goes online only while the
//! disk under the runners' root has that much free (admission); the hook stays as the last check.

/// GiB.
const GIB: u64 = 1 << 30;

/// May another runner go online with `free` bytes free under the runners' root and a minimum of
/// `min_gib` GiB? The error says why not, for runyard-master's journal.
pub fn admit(free: u64, min_gib: u64) -> Result<(), String> {
    if free >= min_gib.saturating_mul(GIB) {
        return Ok(());
    }
    Err(format!(
        "disk: {} GiB free under the runners' root, less than min-free-gib ({min_gib} GiB) that a job needs to start; runyard-cleanup.service and finished jobs free space",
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
}
