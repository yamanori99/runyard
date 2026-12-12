//! What one job slot gets of this host: memory, and optionally CPU. The host enforces it with the
//! cgroup of the runner unit; a workflow does not have to ask for it and cannot exceed it.
//!
//! Memory is not compressible: without a division, one job can take the memory of the others and
//! the kernel then kills whichever process it picks. So by default (`memory-per-job auto`) every
//! runner that goes online gets (host memory - reserve) / job slots as MemoryMax and 90 % of it as
//! MemoryHigh (the kernel reclaims and slows the job down before it kills).
//!
//! What can be shared is shared by weight, in the unit file: CPU (CPUWeight) and disk I/O
//! (IOWeight) are the same for every runner, so a job alone may use the whole host and jobs that
//! compete get even shares. Tasks are limited per runner (TasksMax).
//!
//! The limits are set when a runner takes its seat (`host seat-wait`, the unit's ExecStartPre, as
//! root), with `systemctl set-property --runtime`: they follow the settings and the number of
//! slots in effect at that moment and need no file per unit. A runner that is online keeps the
//! share it got until it next takes a seat.
use crate::sys::{self, Conf};
use std::fs;

pub const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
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
    /// MemoryMax in bytes; None: the unit's own limit.
    pub memory: Option<u64>,
}

/// The share of one job slot. `slots` is None when the host does not limit its jobs (then there
/// is nothing to divide by, and `auto` gives no limit).
pub fn compute(mem: Memory, total: u64, slots: Option<u32>) -> Share {
    let slots = slots.filter(|n| *n > 0);
    let memory = match mem {
        Memory::Off => None,
        Memory::Fixed(b) => Some(b),
        Memory::Auto => slots
            .filter(|_| total > 0)
            .map(|n| (total - reserve(total).min(total)) / u64::from(n)),
    };
    Share { memory }
}

/// MemTotal of this host in bytes (0 if it cannot be read).
pub fn memory_total() -> u64 {
    let f = super::test_env("LAB_RUNNER_MEMINFO").unwrap_or_else(|| "/proc/meminfo".into());
    fs::read_to_string(f)
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("MemTotal:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        })
        .map_or(0, |kib| kib.saturating_mul(1024))
}

/// The setting of a host's file (a value that does not parse counts as the default; `doctor`
/// reports it).
pub fn setting(conf: &Conf) -> Memory {
    conf.values
        .get("LAB_RUNNER_MEMORY_PER_JOB")
        .and_then(|v| parse_memory(v))
        .unwrap_or(Memory::Auto)
}

/// The share of a job slot on this host, from its settings.
pub fn of_host(conf: &Conf) -> Share {
    compute(setting(conf), memory_total(), super::balance::enabled(conf))
}

/// The properties `systemctl set-property` gets for a share. Without a share, the values of the
/// unit file, so that a limit given earlier does not stay.
pub fn properties(s: &Share) -> Vec<String> {
    match s.memory {
        Some(b) => vec![
            format!("MemoryMax={b}"),
            format!("MemoryHigh={}", b / 10 * 9),
        ],
        None => vec![
            "MemoryMax=85%".to_string(),
            "MemoryHigh=infinity".to_string(),
        ],
    }
}

/// Give `unit` its share (as root, when it takes its seat). A failure is returned for the journal;
/// the runner goes online all the same, with the limit of its unit file.
pub fn apply(unit: &str, conf: &Conf) -> Result<Share, String> {
    let s = of_host(conf);
    let props = properties(&s);
    let mut args = vec!["set-property", "--runtime", unit];
    args.extend(props.iter().map(String::as_str));
    let o = sys::capture("systemctl", &args);
    if o.ok {
        Ok(s)
    } else {
        Err(format!(
            "systemctl set-property {unit} failed: {}",
            o.stderr.trim()
        ))
    }
}

/// "5.4 GiB memory" for messages.
pub fn describe(s: &Share) -> String {
    match s.memory {
        Some(b) => format!(
            "{:.1} GiB memory; CPU and disk I/O shared evenly when jobs compete",
            b as f64 / GIB as f64
        ),
        None => "memory not divided (at most 85 % of the host); CPU and disk I/O shared evenly when jobs compete".to_string(),
    }
}

/// The cgroup directory of this process (cgroup v2), for the job hooks: they run inside the
/// runner unit's cgroup.
fn own_cgroup() -> Option<std::path::PathBuf> {
    if let Some(d) = super::test_env("LAB_RUNNER_CGROUP_DIR") {
        return Some(d.into());
    }
    let t = fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = t.lines().find_map(|l| l.strip_prefix("0::"))?;
    Some(std::path::Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/')))
}

/// The memory limit in force for this process's unit, in bytes (None: no limit, or unknown).
pub fn own_memory_limit() -> Option<u64> {
    fs::read_to_string(own_cgroup()?.join("memory.max"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// How many processes of this unit the kernel has killed for lack of memory since it started.
pub fn own_oom_kills() -> Option<u64> {
    fs::read_to_string(own_cgroup()?.join("memory.events"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill "))?
        .trim()
        .parse()
        .ok()
}

/// One line for `status` and `doctor`, and whether it needs attention: a share too small to be
/// of use, or fixed shares that together exceed the host's memory.
pub fn report(conf: &Conf) -> (bool, String) {
    let mem = setting(conf);
    let total = memory_total();
    let slots = super::balance::enabled(conf);
    let s = compute(mem, total, slots);
    let mut text = describe(&s);
    let mut warn = false;
    if let Some(b) = s.memory {
        if b < MIN_USEFUL {
            warn = true;
            text.push_str(
                ". That is little for a job: lower max-concurrent-jobs, or set memory-per-job",
            );
        }
        if let (Memory::Fixed(_), Some(n)) = (mem, slots)
            && total > 0
            && b.saturating_mul(u64::from(n)) > total
        {
            warn = true;
            text.push_str(&format!(
                ". {n} jobs of that size need more than the {:.1} GiB of this host: jobs can be killed for lack of memory",
                total as f64 / GIB as f64
            ));
        }
    } else if mem == Memory::Auto {
        text.push_str(" (memory-per-job auto divides only with a limit on concurrent jobs)");
    }
    (warn, text)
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
    fn properties_set_or_reset_the_limit() {
        let p = properties(&Share {
            memory: Some(10 * GIB),
        });
        assert_eq!(
            p,
            [
                format!("MemoryMax={}", 10 * GIB),
                format!("MemoryHigh={}", 9 * GIB)
            ]
        );
        assert_eq!(
            properties(&Share { memory: None }),
            ["MemoryMax=85%", "MemoryHigh=infinity"]
        );
    }
}
