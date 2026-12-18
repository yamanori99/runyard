//! What a job may use of the host's memory: shared, with a share each job keeps (0.18).
//!
//! The host keeps a reserve for the OS, the runners' listeners and runyard; the rest is the jobs'
//! budget. Each seat has a share of it, budget / seats. Memory is shared like CPU, but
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

use crate::tuning::Tuning;

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const MIB: u64 = 1024 * 1024;
/// Below this a seat is of little use (the runner itself and a toolchain need about 1 GiB).
pub const MIN_USEFUL: u64 = 2 * GIB;

/// The setting `memory-per-job`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    /// (host memory - reserve) / seats.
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

/// What the host keeps for itself (the OS, the runners' listeners, runyard) when the setting
/// `memory-reserve` is auto: an eighth of its memory, at least 1 GiB and at most 4 GiB.
pub fn reserve(total: u64) -> u64 {
    (total / 8).clamp(RESERVE_MIN, 4 * GIB)
}

/// The reserve of this host: the setting `memory-reserve`, never less than [`RESERVE_MIN`], or
/// [`reserve`] when it is auto.
pub fn reserve_of(total: u64, t: &Tuning) -> u64 {
    t.reserve
        .map_or_else(|| reserve(total), |r| r.max(RESERVE_MIN))
}

/// The jobs' budget: the host's memory less its reserve.
pub fn budget_of(total: u64, t: &Tuning) -> u64 {
    total - reserve_of(total, t).min(total)
}

/// `max-concurrent-jobs = auto` counts one job for each this much of the jobs' budget.
pub const AUTO_JOB_MEMORY: u64 = 4 * GIB;

/// `max-concurrent-jobs = auto`: as many jobs as the budget has [`AUTO_JOB_MEMORY`] for, not
/// more than the host has CPUs, 1 at least and 16 at most. With the host's memory or its CPUs
/// not known (0): 2.
pub fn auto_seats(total: u64, cpus: u32, t: &Tuning) -> u32 {
    if total == 0 || cpus == 0 {
        return 2;
    }
    let by_memory = u32::try_from(budget_of(total, t) / AUTO_JOB_MEMORY).unwrap_or(u32::MAX);
    by_memory.min(cpus).clamp(1, 16)
}

/// What runyard's own services (runyard-system.slice) are given room for in runyard.slice, beside
/// the jobs' budget. What runyard itself needs, whatever the host: not a setting.
pub const SYSTEM_ROOM: u64 = 512 * MIB;

/// What stays outside runyard.slice at least, for the OS, sshd and systemd. The floor that keeps
/// the host reachable whatever is set: not a setting.
pub const OS_ROOM: u64 = 512 * MIB;

/// The least a host's reserve may be set to: [`SYSTEM_ROOM`] and [`OS_ROOM`].
pub const RESERVE_MIN: u64 = SYSTEM_ROOM + OS_ROOM;

/// The limits of runyard.slice, which holds every runner and runyard's own services, so that
/// the host stays up whatever the jobs do and whatever runyard-master decides: MemoryMax, the
/// jobs' budget and [`SYSTEM_ROOM`], and never more than the host's memory less
/// [`OS_ROOM`]; MemorySwapMax, what the jobs together may put in swap: a quarter of the budget
/// (each job's share has a quarter of it in swap), or with the setting `swap-per-job` that much
/// for each of the `seats`, the budget at most. The rest of the memory (the reserve less
/// [`SYSTEM_ROOM`], [`OS_ROOM`] at least) stays for the OS, sshd and systemd: when the runners
/// together reach the limit, the kernel reclaims and then ends a job in runyard.slice (each job
/// is one OOM group), never anything outside it. None: the host's memory is not known.
pub fn slice_limits(total: u64, seats: Option<u32>, t: &Tuning) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let budget = budget_of(total, t);
    let max = budget
        .saturating_add(SYSTEM_ROOM)
        .min(total.saturating_sub(OS_ROOM));
    let swap = match (t.swap_per_job, seats.filter(|n| *n > 0)) {
        (Some(per), Some(n)) => per.saturating_mul(u64::from(n)).min(budget),
        _ => budget / 4,
    };
    Some((max, swap))
}

/// The properties of runyard.slice for [`slice_limits`] (systemd's own when not known).
pub fn slice_properties(total: u64, seats: Option<u32>, t: &Tuning) -> Vec<String> {
    match slice_limits(total, seats, t) {
        Some((max, swap)) => vec![format!("MemoryMax={max}"), format!("MemorySwapMax={swap}")],
        None => vec!["MemoryMax=infinity".into(), "MemorySwapMax=infinity".into()],
    }
}

/// What a runner unit is given when it takes a seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    /// The share of one seat in bytes (MemoryLow); None: memory is not divided.
    pub memory: Option<u64>,
    /// The jobs' budget, host memory - reserve: what one job may grow to (MemoryMax).
    pub budget: Option<u64>,
    /// What the job may put in swap (MemorySwapMax): a quarter of its share, or the setting
    /// `swap-per-job`. None with no share.
    pub swap: Option<u64>,
    /// With memory not divided (`memory-per-job off`), what one runner may use at most: the
    /// host's memory less its reserve. None: the host's memory is not known.
    pub ceiling: Option<u64>,
}

/// The share of one seat. `seats` is None when the host does not limit its jobs (then there
/// is nothing to divide by, and `auto` gives no limit).
pub fn compute(mem: Memory, total: u64, seats: Option<u32>, t: &Tuning) -> Share {
    let seats = seats.filter(|n| *n > 0);
    let budget = (total > 0).then(|| budget_of(total, t));
    let memory = match mem {
        Memory::Off => None,
        Memory::Fixed(b) => Some(b),
        Memory::Auto => seats.zip(budget).map(|(n, b)| b / u64::from(n)),
    };
    Share {
        budget: memory.and(budget).map(|b| b.max(memory.unwrap_or(0))),
        swap: memory.map(|m| t.swap_per_job.unwrap_or(m / 4)),
        ceiling: budget.filter(|b| *b > 0),
        memory,
    }
}

/// The properties `systemctl set-property` gets for a share, with the memory.high the job starts
/// with (from [`highs`]). The share is protected (MemoryLow), the job may grow to the budget
/// (MemoryMax), and a quarter of its share may go to swap ([`Share::swap`]): beyond that the
/// kernel reclaims its page cache instead of moving it to swap, which slows a job far more.
/// Without a share, no division: the runner may use what the host does not keep for itself
/// ([`Share::ceiling`]; 85 % of the host, the unit file's value, when its memory is not known),
/// so that a limit given earlier does not stay.
pub fn properties(s: &Share, high: Option<u64>) -> Vec<String> {
    match (s.memory, s.budget) {
        (Some(b), Some(max)) => vec![
            format!("MemoryLow={b}"),
            format!("MemoryHigh={}", high.unwrap_or(max).clamp(b.min(max), max)),
            format!("MemoryMax={max}"),
            format!("MemorySwapMax={}", s.swap.unwrap_or(b / 4)),
        ],
        _ => vec![
            "MemoryLow=0".to_string(),
            "MemoryHigh=infinity".to_string(),
            s.ceiling
                .map_or_else(|| "MemoryMax=85%".to_string(), |c| format!("MemoryMax={c}")),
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
        _ => format!(
            "memory not divided ({}); CPU and disk I/O shared evenly when jobs compete",
            s.ceiling.map_or_else(
                || "at most 85 % of the host".to_string(),
                |c| format!("at most {:.1} GiB for a runner", c as f64 / GIB as f64)
            )
        ),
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
    /// A job: what it used at most the last times it ran. An idle runner: what the queued job
    /// it may take next is expected to need (method E: the heaviest queued jobs of its
    /// repository, one per idle runner). 0: not known.
    pub expected: u64,
}

/// What an online runner is counted to need when another runner may go online (M1) or must give
/// its seat up: what it uses or is expected to grow to (a job: its record; an idle runner: the
/// queued job it may take next), its share at least (a job may reach an idle runner at any
/// moment).
pub fn committed(j: &Job, share: u64) -> u64 {
    j.current.max(j.expected).max(share)
}

fn gib(b: u64) -> f64 {
    b as f64 / GIB as f64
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

/// M1: may another runner go online? What the online runners need ([`committed`]: a running
/// job as much as it is known to grow to) and a share for the new one must fit in the budget, so
/// that a heavy job is not slowed or stopped for a job that came later: the new job waits on
/// GitHub instead, where waiting costs no job time. And the memory that is free, plus what running
/// jobs use beyond their shares, must cover one share. Err: the reason.
pub fn admit(available: u64, budget: u64, jobs: &[Job], share: u64) -> Result<(), String> {
    admit_one(available, budget, jobs, share, 0)
}

/// M1 for a runner whose next job is expected to need `next` (method E; 0: not known): it is
/// counted as that, a share at least, as [`admit`] counts any new runner.
pub fn admit_one(
    available: u64,
    budget: u64,
    jobs: &[Job],
    share: u64,
    next: u64,
) -> Result<(), String> {
    let need: u64 = jobs.iter().map(|j| committed(j, share)).sum();
    let new = next.max(share);
    if need.saturating_add(new) > budget {
        let heavy: Vec<String> = jobs
            .iter()
            .filter(|j| committed(j, share) > share)
            .map(|j| {
                format!(
                    "{} ({:.1} GiB{})",
                    j.unit,
                    gib(committed(j, share)),
                    if j.busy {
                        ""
                    } else {
                        ", idle: its next queued job"
                    }
                )
            })
            .collect();
        return Err(format!(
            "memory: the online runners need {:.1} GiB{} and another job {:.1} GiB, more than the {:.1} GiB of the jobs' budget",
            gib(need),
            if heavy.is_empty() {
                String::new()
            } else {
                format!(
                    ", the runners counted beyond their shares, at the size of their jobs: {}",
                    heavy.join(", ")
                )
            },
            gib(new),
            gib(budget)
        ));
    }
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

/// The budget is nearly used up (M4 may act) when less than this is left of it: 1/32 of the
/// budget, at least 256 MiB.
pub fn short(budget: u64, used: u64) -> bool {
    budget.saturating_sub(used) < (budget / 32).max(256 * MIB)
}

/// An idle runner to give its seat up because the online runners need more than the budget
/// ([`committed`]), as when a job is known to grow far beyond its share: the one that uses least.
/// A runner with a job never gives its seat up here, nor one in `handing` (GitHub may be handing
/// it a queued job: [`crate::seats::HANDOFF`]); with only those idle, nothing gives its seat up
/// (the job each gets is counted, M2-M4 and the host's limit still hold).
pub fn shed<'a>(
    budget: u64,
    jobs: &'a [Job],
    share: u64,
    handing: &std::collections::BTreeSet<String>,
) -> Option<&'a Job> {
    let need: u64 = jobs.iter().map(|j| committed(j, share)).sum();
    if need <= budget {
        return None;
    }
    jobs.iter()
        .filter(|j| !j.busy && !handing.contains(&j.unit))
        .min_by_key(|j| (j.current, j.unit.clone()))
}

/// Is this a job within its share that waits for memory: one that M4 stops another job for?
pub fn starved(j: &Job, share: u64) -> bool {
    j.busy && j.waiting && j.current <= share
}

/// M4, the last resort: the job to stop, if for `after` seconds
/// ([`Tuning::memory_stop_after`]) a job within its share has waited
/// for memory ([`starved`]; the caller counts the time) while another runs beyond its share, and
/// the jobs' budget is nearly used up (`short`: the kernel would otherwise kill for lack of
/// memory, and take the whole job, its log too). The one furthest beyond its share. Never a job
/// within its share, never an idle runner, and nothing when no other job waits or memory is
/// left: then M3 only slows.
pub fn victim(jobs: &[Job], share: u64, stalled_for: f64, short: bool, after: f64) -> Option<&Job> {
    if !short || stalled_for < after || !jobs.iter().any(|j| starved(j, share)) {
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

    fn d() -> Tuning {
        Tuning::default()
    }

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
        // 20 GiB, 3 seats: reserve 2.5 GiB, 17.5 / 3
        let s = compute(Memory::Auto, 20 * GIB, Some(3), &d());
        assert_eq!(s.memory, Some((20 * GIB - 20 * GIB / 8) / 3));
        // the reserve is at least 1 GiB and at most 4 GiB
        assert_eq!(reserve(4 * GIB), GIB);
        assert_eq!(reserve(64 * GIB), 4 * GIB);
        // the shares never add up to more than the host has
        for (total, n) in [(GIB, 16), (4 * GIB, 1), (256 * GIB, 7)] {
            let s = compute(Memory::Auto, total, Some(n), &d());
            assert!(s.memory.unwrap_or(u64::MAX) * u64::from(n) <= total);
        }
        // no limit on the jobs, or memory unknown: nothing to divide
        assert_eq!(compute(Memory::Auto, 20 * GIB, None, &d()).memory, None);
        assert_eq!(compute(Memory::Auto, 20 * GIB, Some(0), &d()).memory, None);
        assert_eq!(compute(Memory::Auto, 0, Some(2), &d()).memory, None);
        // a fixed size is taken as it is; off divides nothing
        assert_eq!(
            compute(Memory::Fixed(8 * GIB), 20 * GIB, Some(3), &d()).memory,
            Some(8 * GIB)
        );
        assert_eq!(compute(Memory::Off, 20 * GIB, Some(3), &d()).memory, None);
    }

    #[test]
    fn properties_protect_the_share_and_reset_without_one() {
        let s = Share {
            memory: Some(5 * GIB),
            budget: Some(15 * GIB),
            swap: Some(5 * GIB / 4),
            ceiling: Some(15 * GIB),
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
                    budget: None,
                    swap: None,
                    ceiling: None,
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
        // not divided, the host's memory known: a runner may use what the host does not keep
        let off = compute(Memory::Off, 20 * GIB, Some(3), &d());
        assert_eq!(
            properties(&off, None),
            [
                "MemoryLow=0".to_string(),
                "MemoryHigh=infinity".to_string(),
                format!("MemoryMax={}", 20 * GIB - 20 * GIB / 8),
                "MemorySwapMax=infinity".to_string()
            ]
        );
        assert!(describe(&off).contains("at most 17.5 GiB for a runner"));
    }

    #[test]
    fn the_automatic_number_of_jobs_follows_memory_and_cpus() {
        // 20 GiB, 8 CPUs: a budget of 17.5 GiB has room for 4 jobs of 4 GiB
        assert_eq!(auto_seats(20 * GIB, 8, &d()), 4);
        // fewer CPUs than that: one job each
        assert_eq!(auto_seats(20 * GIB, 2, &d()), 2);
        // a small host still runs one job, a large one at most 16
        assert_eq!(auto_seats(4 * GIB, 4, &d()), 1);
        assert_eq!(auto_seats(512 * GIB, 128, &d()), 16);
        // a larger reserve leaves room for fewer
        let t = Tuning {
            reserve: Some(8 * GIB),
            ..Tuning::default()
        };
        assert_eq!(auto_seats(20 * GIB, 8, &t), 3);
        // not known: what every host had before
        assert_eq!(auto_seats(0, 8, &d()), 2);
        assert_eq!(auto_seats(20 * GIB, 0, &d()), 2);
    }

    #[test]
    fn the_hosts_reserve_and_swap_follow_its_settings() {
        // memory-reserve 6G on 64 GiB: a budget of 58 GiB instead of 60
        let t = Tuning {
            reserve: Some(6 * GIB),
            swap_per_job: Some(GIB),
            ..Tuning::default()
        };
        let s = compute(Memory::Auto, 64 * GIB, Some(4), &t);
        assert_eq!(s.budget, Some(58 * GIB));
        assert_eq!(s.memory, Some(58 * GIB / 4));
        assert_eq!(s.swap, Some(GIB));
        assert!(properties(&s, None).contains(&format!("MemorySwapMax={GIB}")));
        // runyard.slice: the budget and runyard's room; swap for each seat
        assert_eq!(
            slice_limits(64 * GIB, Some(4), &t),
            Some((58 * GIB + SYSTEM_ROOM, 4 * GIB))
        );
        // without a limit on the jobs there is nothing to multiply by
        assert_eq!(
            slice_limits(64 * GIB, None, &t).map(|(_, swap)| swap),
            Some(58 * GIB / 4)
        );
        // no swap for the jobs
        let none = Tuning {
            swap_per_job: Some(0),
            ..Tuning::default()
        };
        assert_eq!(
            compute(Memory::Auto, 20 * GIB, Some(2), &none).swap,
            Some(0)
        );
        assert_eq!(
            slice_limits(20 * GIB, Some(2), &none).map(|(_, swap)| swap),
            Some(0)
        );
        // a reserve below the floor is not taken, however it came to be in the file, and one
        // larger than the host leaves no budget rather than a wrong one
        let low = Tuning {
            reserve: Some(1),
            ..Tuning::default()
        };
        assert_eq!(reserve_of(8 * GIB, &low), RESERVE_MIN);
        let huge = Tuning {
            reserve: Some(100 * GIB),
            ..Tuning::default()
        };
        assert_eq!(budget_of(8 * GIB, &huge), 0);
        for total in [GIB, 2 * GIB, 8 * GIB, 64 * GIB] {
            for t in [&t, &low, &huge, &none] {
                let (max, _) = slice_limits(total, Some(3), t).unwrap();
                assert!(total - max >= OS_ROOM, "{total}: {max}");
            }
        }
    }

    fn job(unit: &str, current: u64, high: u64) -> Job {
        Job {
            unit: unit.into(),
            current,
            high,
            busy: true,
            waiting: false,
            expected: 0,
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
        assert_eq!(victim(&jobs, share, 600.0, true, 30.0), None);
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
    fn a_runner_is_counted_as_the_queued_job_it_stands_for() {
        // 4 seats of 4.1 GiB on 16.4 GiB; two JETLS jobs known at 6.1 and 8.3 GiB run
        let share = 4_400_000_000;
        let budget = 17_600_000_000;
        let src = Job {
            expected: 6_550_000_000,
            ..job("src", 1_000_000_000, budget)
        };
        let test = Job {
            expected: 8_900_000_000,
            ..job("test", 1_000_000_000, budget)
        };
        let jobs = [src.clone(), test];
        // a light job (or nothing known) is still counted as a share: as before, no seat
        assert_eq!(
            admit_one(14 * GIB, budget, &jobs, share, 0),
            admit(14 * GIB, budget, &jobs, share)
        );
        assert!(admit_one(14 * GIB, budget, &jobs, share, GIB).is_err());
        // beside src alone: a queued job of 4 GiB fits, one of 12 GiB does not, and says so
        assert!(admit_one(14 * GIB, budget, std::slice::from_ref(&src), share, 4 * GIB).is_ok());
        let e = admit_one(
            14 * GIB,
            budget,
            std::slice::from_ref(&src),
            share,
            12 * GIB,
        )
        .err();
        assert!(e.is_some_and(|e| e.contains("another job 12.0 GiB")));
        // an idle runner standing for a queued 7 GiB job holds that room
        let idle7 = Job {
            expected: 7 * GIB,
            ..idle("i", 1, budget)
        };
        assert!(admit_one(14 * GIB, budget, &[src, idle7], share, 0).is_err());
    }

    #[test]
    fn runyard_slice_leaves_the_host_its_memory() {
        for total in [
            GIB,
            2 * GIB,
            4 * GIB,
            8 * GIB,
            20 * GIB,
            64 * GIB,
            512 * GIB,
        ] {
            let (max, swap) = slice_limits(total, None, &d()).unwrap();
            let budget = total - reserve(total);
            // every job may still reach the budget, and runyard's services have room beside it
            assert!(max >= budget.min(total - SYSTEM_ROOM), "{total}");
            // the OS, sshd and systemd keep 512 MiB at least, outside runyard.slice
            assert!(total - max >= SYSTEM_ROOM, "{total}: {max}");
            assert!(total - max >= OS_ROOM, "{total}: {max}");
            assert_eq!(swap, budget / 4);
        }
        // 20 GiB: a budget of 17.5 GiB, runyard.slice at most 18 GiB, 2 GiB left to the host
        assert_eq!(
            slice_properties(20 * GIB, None, &d()),
            [
                format!("MemoryMax={}", 18 * GIB),
                format!("MemorySwapMax={}", 35 * GIB / 8)
            ]
        );
        assert_eq!(slice_limits(0, None, &d()), None);
        assert_eq!(slice_properties(0, None, &d())[0], "MemoryMax=infinity");
    }

    #[test]
    fn admission_counts_what_can_be_taken_back() {
        let jobs = [job("a", 9 * GIB, 15 * GIB)];
        assert!(admit(GIB, 15 * GIB, &jobs, 5 * GIB).is_ok()); // 1 free + 4 beyond the share
        let e = admit(GIB, 15 * GIB, &[job("a", 5 * GIB, 15 * GIB)], 5 * GIB).err();
        assert!(e.is_some_and(|e| e.contains("promised 5.0 GiB")));
    }

    #[test]
    fn a_job_known_to_be_heavy_keeps_its_room() {
        // studies grew to 6.6 GiB last time; 4 seats of 4.1 GiB on 16.4 GiB
        let share = 4_400_000_000;
        let budget = 17_600_000_000;
        let studies = Job {
            expected: 7_100_000_000,
            ..job("studies", 1_000_000_000, budget)
        };
        let two_idle = [studies.clone(), idle("a", 1, budget), idle("b", 1, budget)];
        // a fourth runner would leave studies less than it needs: it stays on standby
        let e = admit(10 * GIB, budget, &two_idle, share).err();
        assert!(e.is_some_and(|e| e.contains("studies (6.6 GiB)")));
        // with nothing known, the same jobs let it go online
        let unknown = [
            job("studies", 1_000_000_000, budget),
            idle("a", 1, budget),
            idle("b", 1, budget),
        ];
        assert!(admit(10 * GIB, budget, &unknown, share).is_ok());
        // already four online: one idle runner gives its seat up, never the job
        let three_idle = [
            studies,
            idle("a", 1, budget),
            idle("b", 1, budget),
            idle("c", 0, budget),
        ];
        assert_eq!(
            shed(budget, &three_idle, share, &Default::default()).map(|j| j.unit.as_str()),
            Some("c")
        );
        assert_eq!(shed(budget, &unknown, share, &Default::default()), None);
        // one GitHub may be handing a job to is passed over; with none other idle, none goes
        let c: std::collections::BTreeSet<String> = ["c".to_string()].into();
        assert_eq!(
            shed(budget, &three_idle, share, &c).map(|j| j.unit.as_str()),
            Some("a")
        );
        let all: std::collections::BTreeSet<String> =
            ["a", "b", "c"].iter().map(|x| x.to_string()).collect();
        assert_eq!(shed(budget, &three_idle, share, &all), None);
    }

    #[test]
    fn only_a_job_beyond_its_share_is_stopped_and_only_under_pressure() {
        let jobs = [
            job("a", 9 * GIB, 0),
            waiting("b", 3 * GIB, 0),
            job("c", 7 * GIB, 0),
        ];
        assert_eq!(victim(&jobs, 5 * GIB, 5.0, true, 30.0), None);
        assert_eq!(
            victim(&jobs, 5 * GIB, 31.0, true, 30.0).map(|j| j.unit.as_str()),
            Some("a")
        );
        // nobody within the share suffers: nobody is stopped
        let over = [job("a", 9 * GIB, 0), job("c", 7 * GIB, 0)];
        assert_eq!(victim(&over, 5 * GIB, 60.0, true, 30.0), None);
        // all within the share: nobody
        assert_eq!(
            victim(&[waiting("b", 3 * GIB, 0)], 5 * GIB, 60.0, true, 30.0),
            None
        );
        // memory is left in the budget: M3 slows, nobody is stopped
        assert_eq!(victim(&jobs, 5 * GIB, 31.0, false, 30.0), None);
        // the job within its share does not wait: nobody (a job slowed by its own limit)
        let calm = [job("a", 9 * GIB, 0), job("b", 3 * GIB, 0)];
        assert_eq!(victim(&calm, 5 * GIB, 60.0, true, 30.0), None);
        // an idle runner is neither stopped nor a reason to stop
        let idle_only = [job("a", 9 * GIB, 0), idle("b", GIB, 0)];
        assert_eq!(victim(&idle_only, 5 * GIB, 60.0, true, 30.0), None);
    }

    #[test]
    fn pressure_file() {
        let t = "some avg10=12.50 avg60=3.00 avg300=1.00 total=1\nfull avg10=8.25 avg60=2.00 avg300=0.50 total=2\n";
        assert_eq!(parse_pressure(t), Some(8.25));
        assert_eq!(parse_pressure("some avg10=1.00"), None);
    }
}
