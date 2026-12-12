//! What a job may use of the host's memory: shared, with a share each job keeps (0.18).
//!
//! The host keeps a reserve for the OS, the runners' listeners and runyard; the rest is the jobs'
//! budget. Each job slot has a share of it, budget / job slots. Memory is shared like CPU, but
//! with the share as a promise: a job within its share is never slowed or stopped for another.
//!
//! - **M1, admission** ([`admit`]): a runner goes online only if the memory that is free, plus
//!   what running jobs use beyond their shares (it can be taken back), covers a share.
//! - **M2, growth** ([`highs`]): a running job may grow into what the other jobs do not use or
//!   hold as their shares; one job alone may use the whole budget.
//! - **M3, giving back** ([`highs`]): when others need their shares, the memory.high of a job
//!   beyond its share comes down step by step, to its share at the lowest: it is slowed (the
//!   kernel reclaims its memory), not stopped.
//! - **M4, stopping** ([`victim`]): only if memory pressure stays high while a job within its
//!   share runs, the job furthest beyond its share is stopped. A job within its share is never
//!   chosen.
//!
//! Before 0.18 each job had its share as a fixed limit (MemoryMax), whatever the others used.

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const MIB: u64 = 1024 * 1024;
/// Below this a job slot is of little use (the runner itself and a toolchain need about 1 GiB).
pub const MIN_USEFUL: u64 = 2 * GIB;

/// The setting `memory-per-job`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    /// (host memory - reserve) / job slots.
    Auto,
    /// No division: the unit's own limit (85 % of the host) only.
    Off,
    /// This many bytes for each job, whatever the host has.
    Fixed(u64),
}

/// `auto`, `off`, or a size like `6G` or `4096M` (at least 512M).
pub fn parse_memory(v: &str) -> Option<Memory> {
    match v {
        "auto" => return Some(Memory::Auto),
        "off" => return Some(Memory::Off),
        _ => {}
    }
    let (n, unit) = v.split_at(v.len().checked_sub(1)?);
    let n: u64 = n.parse().ok()?;
    let bytes = match unit {
        "G" => n.checked_mul(GIB)?,
        "M" => n.checked_mul(MIB)?,
        _ => return None,
    };
    (bytes >= 512 * MIB).then_some(Memory::Fixed(bytes))
}

/// What the host keeps for itself (the OS, the runners' listeners, runyard): an eighth of its
/// memory, at least 1 GiB and at most 4 GiB.
pub fn reserve(total: u64) -> u64 {
    (total / 8).clamp(GIB, 4 * GIB)
}

/// What a runner unit is given when it takes a seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    /// The share of one job slot in bytes (MemoryLow); None: memory is not divided.
    pub memory: Option<u64>,
    /// The jobs' budget, host memory - reserve: what one job may grow to (MemoryMax).
    pub budget: Option<u64>,
}

/// The share of one job slot. `slots` is None when the host does not limit its jobs (then there
/// is nothing to divide by, and `auto` gives no limit).
pub fn compute(mem: Memory, total: u64, slots: Option<u32>) -> Share {
    let slots = slots.filter(|n| *n > 0);
    let budget = (total > 0).then(|| total - reserve(total).min(total));
    let memory = match mem {
        Memory::Off => None,
        Memory::Fixed(b) => Some(b),
        Memory::Auto => slots.zip(budget).map(|(n, b)| b / u64::from(n)),
    };
    Share {
        budget: memory.and(budget).map(|b| b.max(memory.unwrap_or(0))),
        memory,
    }
}

/// The properties `systemctl set-property` gets for a share, with the memory.high the job starts
/// with (from [`highs`]). The share is protected (MemoryLow), the job may grow to the budget
/// (MemoryMax), and a quarter of its share may go to swap: beyond that the kernel reclaims its
/// page cache instead of moving it to swap, which slows a job far more. Without a share, the
/// values of the unit file, so that a limit given earlier does not stay.
pub fn properties(s: &Share, high: Option<u64>) -> Vec<String> {
    match (s.memory, s.budget) {
        (Some(b), Some(max)) => vec![
            format!("MemoryLow={b}"),
            format!("MemoryHigh={}", high.unwrap_or(max).clamp(b.min(max), max)),
            format!("MemoryMax={max}"),
            format!("MemorySwapMax={}", b / 4),
        ],
        _ => vec![
            "MemoryLow=0".to_string(),
            "MemoryHigh=infinity".to_string(),
            "MemoryMax=85%".to_string(),
            "MemorySwapMax=infinity".to_string(),
        ],
    }
}

/// "5.4 GiB memory kept for each job, up to 17.5 GiB when free" for messages.
pub fn describe(s: &Share) -> String {
    match (s.memory, s.budget) {
        (Some(b), Some(max)) => format!(
            "{:.1} GiB memory kept for each job, up to {:.1} GiB while others do not need theirs; CPU and disk I/O shared evenly when jobs compete",
            b as f64 / GIB as f64,
            max as f64 / GIB as f64
        ),
        _ => "memory not divided (at most 85 % of the host); CPU and disk I/O shared evenly when jobs compete".to_string(),
    }
}

/// How far memory.high comes down in one look (M3): a job beyond its share is slowed gradually.
pub const STEP: u64 = 512 * MIB;
/// Changes of memory.high smaller than this are not made.
pub const SLACK: u64 = 64 * MIB;

/// A running job (an online runner) as runyard-master sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub unit: String,
    /// memory.current in bytes.
    pub current: u64,
    /// memory.high in force, in bytes.
    pub high: u64,
    /// A job runs on it (Runner.Worker is there); an idle runner is only its listener.
    pub busy: bool,
    /// Its own tasks wait for memory (its memory pressure is high).
    pub waiting: bool,
}

/// What each job holds back from the others: its share, or what it uses if more. An idle runner
/// holds only what it uses: its share is kept for the job it may get, which takes it back from
/// the others (M3) once it runs, not before. Holding it for an idle runner slowed and then
/// stopped a job that ran alone (0.18.2).
fn held(j: &Job, share: u64) -> u64 {
    if j.busy {
        j.current.max(share)
    } else {
        j.current
    }
}

/// M1: may another runner go online? The memory that is free, plus what running jobs use beyond
/// their shares (M3 takes it back), must cover one share. Err: the reason.
pub fn admit(available: u64, jobs: &[Job], share: u64) -> Result<(), String> {
    let back: u64 = jobs.iter().map(|j| j.current.saturating_sub(share)).sum();
    if available.saturating_add(back) >= share {
        Ok(())
    } else {
        Err(format!(
            "memory: {:.1} GiB free and {:.1} GiB above their shares in running jobs; a job here is promised {:.1} GiB",
            available as f64 / GIB as f64,
            back as f64 / GIB as f64,
            share as f64 / GIB as f64
        ))
    }
}

/// M2 and M3: the memory.high each job should have, for the jobs whose value should change.
/// A job may grow into what the others neither use nor hold as their shares (at least its own
/// share); a value that has to come down comes down by at most [`STEP`] per look.
pub fn highs(jobs: &[Job], share: u64, budget: u64) -> Vec<(String, u64)> {
    let all: u64 = jobs.iter().map(|j| held(j, share)).sum();
    jobs.iter()
        .filter_map(|j| {
            let others = all - held(j, share);
            let target = budget
                .saturating_sub(others)
                .max(share)
                .min(budget.max(share));
            let new = if target >= j.high {
                target
            } else {
                target.max(j.high.saturating_sub(STEP))
            };
            (new.abs_diff(j.high) >= SLACK).then(|| (j.unit.clone(), new))
        })
        .collect()
}

/// After this many seconds of high memory pressure M4 may stop a job.
pub const STALL_SECS: f64 = 30.0;
/// The share of time (percent, PSI "full avg10") all tasks of the jobs wait for memory that counts
/// as high pressure.
pub const PRESSURE: f64 = 10.0;

/// Is this a job within its share that waits for memory: one that M4 stops another job for?
pub fn starved(j: &Job, share: u64) -> bool {
    j.busy && j.waiting && j.current <= share
}

/// M4: the job to stop, if for [`STALL_SECS`] a job within its share has waited for memory
/// ([`starved`]; the caller counts the time) while another runs beyond its share: the one
/// furthest beyond it. Never a job within its share, never an idle runner, and nothing when no
/// other job waits: a job slowed only by its own memory.high is not in anybody's way.
pub fn victim(jobs: &[Job], share: u64, stalled_for: f64) -> Option<&Job> {
    if stalled_for < STALL_SECS || !jobs.iter().any(|j| starved(j, share)) {
        return None;
    }
    jobs.iter()
        .filter(|j| j.busy && j.current > share)
        .max_by_key(|j| (j.current - share, std::cmp::Reverse(j.unit.clone())))
}

/// "full avg10" from a cgroup's memory.pressure.
pub fn parse_pressure(text: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix("full "))?
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("avg10="))?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_parses() {
        assert_eq!(parse_memory("auto"), Some(Memory::Auto));
        assert_eq!(parse_memory("off"), Some(Memory::Off));
        assert_eq!(parse_memory("6G"), Some(Memory::Fixed(6 * GIB)));
        assert_eq!(parse_memory("4096M"), Some(Memory::Fixed(4 * GIB)));
        for bad in [
            "",
            "G",
            "6",
            "6g",
            "100M",
            "-1G",
            "1.5G",
            "99999999999999999999G",
        ] {
            assert_eq!(parse_memory(bad), None, "{bad}");
        }
    }

    #[test]
    fn memory_is_divided_by_the_job_slots_after_the_reserve() {
        // 20 GiB, 3 slots: reserve 2.5 GiB, 17.5 / 3
        let s = compute(Memory::Auto, 20 * GIB, Some(3));
        assert_eq!(s.memory, Some((20 * GIB - 20 * GIB / 8) / 3));
        // the reserve is at least 1 GiB and at most 4 GiB
        assert_eq!(reserve(4 * GIB), GIB);
        assert_eq!(reserve(64 * GIB), 4 * GIB);
        // the shares never add up to more than the host has
        for (total, n) in [(GIB, 16), (4 * GIB, 1), (256 * GIB, 7)] {
            let s = compute(Memory::Auto, total, Some(n));
            assert!(s.memory.unwrap_or(u64::MAX) * u64::from(n) <= total);
        }
        // no limit on the jobs, or memory unknown: nothing to divide
        assert_eq!(compute(Memory::Auto, 20 * GIB, None).memory, None);
        assert_eq!(compute(Memory::Auto, 20 * GIB, Some(0)).memory, None);
        assert_eq!(compute(Memory::Auto, 0, Some(2)).memory, None);
        // a fixed size is taken as it is; off divides nothing
        assert_eq!(
            compute(Memory::Fixed(8 * GIB), 20 * GIB, Some(3)).memory,
            Some(8 * GIB)
        );
        assert_eq!(compute(Memory::Off, 20 * GIB, Some(3)).memory, None);
    }

    #[test]
    fn properties_protect_the_share_and_reset_without_one() {
        let s = Share {
            memory: Some(5 * GIB),
            budget: Some(15 * GIB),
        };
        assert_eq!(
            properties(&s, Some(9 * GIB)),
            [
                format!("MemoryLow={}", 5 * GIB),
                format!("MemoryHigh={}", 9 * GIB),
                format!("MemoryMax={}", 15 * GIB),
                format!("MemorySwapMax={}", 5 * GIB / 4)
            ]
        );
        // memory.high stays between the share and the budget
        assert!(properties(&s, Some(GIB)).contains(&format!("MemoryHigh={}", 5 * GIB)));
        assert!(properties(&s, None).contains(&format!("MemoryHigh={}", 15 * GIB)));
        assert_eq!(
            properties(
                &Share {
                    memory: None,
                    budget: None
                },
                None
            ),
            [
                "MemoryLow=0",
                "MemoryHigh=infinity",
                "MemoryMax=85%",
                "MemorySwapMax=infinity"
            ]
        );
    }

    fn job(unit: &str, current: u64, high: u64) -> Job {
        Job {
            unit: unit.into(),
            current,
            high,
            busy: true,
            waiting: false,
        }
    }

    fn idle(unit: &str, current: u64, high: u64) -> Job {
        Job {
            busy: false,
            ..job(unit, current, high)
        }
    }

    fn waiting(unit: &str, current: u64, high: u64) -> Job {
        Job {
            waiting: true,
            ..job(unit, current, high)
        }
    }

    #[test]
    fn idle_runners_do_not_squeeze_a_job_that_runs_alone() {
        // 0.18.2 on a real host: one job of 5.6 GiB, three idle runners, share 4.1 of 16.4 GiB.
        // Its memory.high was brought down to 4.2 GiB, and M4 stopped it.
        let share = 4_400_000_000;
        let budget = 17_630_900_224;
        let jobs = [
            job("studies", 6_000_000_000, budget),
            idle("a", 150_000_000, budget),
            idle("b", 150_000_000, budget),
            idle("c", 150_000_000, budget),
        ];
        let h = highs(&jobs, share, budget);
        assert!(
            h.iter().all(|(u, v)| u != "studies" || *v >= 6_000_000_000),
            "{h:?}"
        );
        assert_eq!(victim(&jobs, share, 600.0), None);
    }

    #[test]
    fn a_job_alone_may_use_the_budget() {
        let h = highs(&[job("a", GIB, 5 * GIB)], 5 * GIB, 15 * GIB);
        assert_eq!(h, vec![("a".to_string(), 15 * GIB)]);
    }

    #[test]
    fn a_job_beyond_its_share_gives_back_step_by_step() {
        // a uses 11 GiB; b comes online: a's high comes down towards 15 - 5 = 10, by a step
        let jobs = [job("a", 11 * GIB, 15 * GIB), job("b", GIB, 15 * GIB)];
        let h = highs(&jobs, 5 * GIB, 15 * GIB);
        assert!(h.contains(&("a".to_string(), 15 * GIB - STEP)), "{h:?}");
        // b comes down too (to its share at the lowest: 15 - 11 < 5), which does not slow it
        assert!(h.contains(&("b".to_string(), 15 * GIB - STEP)), "{h:?}");
        // after enough looks: a at 15 - 5 (b's share), b at its share
        let mut jobs = jobs.to_vec();
        for _ in 0..40 {
            for (u, v) in highs(&jobs, 5 * GIB, 15 * GIB) {
                if let Some(j) = jobs.iter_mut().find(|j| j.unit == u) {
                    j.high = v;
                }
            }
        }
        assert_eq!(jobs[0].high, 10 * GIB);
        assert_eq!(jobs[1].high, 5 * GIB);
    }

    #[test]
    fn admission_counts_what_can_be_taken_back() {
        let jobs = [job("a", 9 * GIB, 15 * GIB)];
        assert!(admit(GIB, &jobs, 5 * GIB).is_ok()); // 1 free + 4 beyond the share
        let e = admit(GIB, &[job("a", 5 * GIB, 15 * GIB)], 5 * GIB).err();
        assert!(e.is_some_and(|e| e.contains("promised 5.0 GiB")));
    }

    #[test]
    fn only_a_job_beyond_its_share_is_stopped_and_only_under_pressure() {
        let jobs = [
            job("a", 9 * GIB, 0),
            waiting("b", 3 * GIB, 0),
            job("c", 7 * GIB, 0),
        ];
        assert_eq!(victim(&jobs, 5 * GIB, 5.0), None);
        assert_eq!(
            victim(&jobs, 5 * GIB, 31.0).map(|j| j.unit.as_str()),
            Some("a")
        );
        // nobody within the share suffers: nobody is stopped
        let over = [job("a", 9 * GIB, 0), job("c", 7 * GIB, 0)];
        assert_eq!(victim(&over, 5 * GIB, 60.0), None);
        // all within the share: nobody
        assert_eq!(victim(&[waiting("b", 3 * GIB, 0)], 5 * GIB, 60.0), None);
        // the job within its share does not wait: nobody (a job slowed by its own limit)
        let calm = [job("a", 9 * GIB, 0), job("b", 3 * GIB, 0)];
        assert_eq!(victim(&calm, 5 * GIB, 60.0), None);
        // an idle runner is neither stopped nor a reason to stop
        let idle_only = [job("a", 9 * GIB, 0), idle("b", GIB, 0)];
        assert_eq!(victim(&idle_only, 5 * GIB, 60.0), None);
    }

    #[test]
    fn pressure_file() {
        let t = "some avg10=12.50 avg60=3.00 avg300=1.00 total=1\nfull avg10=8.25 avg60=2.00 avg300=0.50 total=2\n";
        assert_eq!(parse_pressure(t), Some(8.25));
        assert_eq!(parse_pressure("some avg10=1.00"), None);
    }
}
