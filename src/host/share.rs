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
//! The limits are set when a runner takes its seat (`host seat-check`, the unit's ExecCondition, as
//! root), with `systemctl set-property --runtime`: they follow the settings and the number of
//! slots in effect at that moment and need no file per unit. A runner that is online keeps the
//! share it got until it next takes a seat.
use crate::sys::{self, Conf};
pub use runyard_sched::memory::{
    GIB, MIN_USEFUL, Memory, Share, compute, describe, parse_memory, properties,
};
use std::fs;

/// MemTotal of this host in bytes (0 if it cannot be read).
pub fn memory_total() -> u64 {
    let f = super::test_env("RUNYARD_MEMINFO").unwrap_or_else(|| "/proc/meminfo".into());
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
        .get("RUNYARD_MEMORY_PER_JOB")
        .and_then(|v| parse_memory(v))
        .unwrap_or(Memory::Auto)
}

/// The share of a job slot on this host, from its settings.
pub fn of_host(conf: &Conf) -> Share {
    compute(setting(conf), memory_total(), super::balance::enabled(conf))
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

/// The cgroup directory of this process (cgroup v2), for the job hooks: they run inside the
/// runner unit's cgroup.
fn own_cgroup() -> Option<std::path::PathBuf> {
    if let Some(d) = super::test_env("RUNYARD_CGROUP_DIR") {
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
