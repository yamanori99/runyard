//! What a job may use of the host's memory.
//!
//! Each job slot gets (host memory - reserve) / job slots as its limit; the reserve keeps the OS,
//! the runners' listeners and runyard alive whatever the jobs do.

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
