//! The host-wide limit on concurrent jobs (max-concurrent-jobs). The seats keep it
//! (host/master/seats.rs: a runner is online only while it holds one of `limit` seats, recorded
//! as /run/runyard-seats/seat.<unit>); this module reads the limit and reports the seats for
//! `status` and `doctor`.

use crate::sys::{Conf, Host};
use std::fs;

pub const SEAT_DIR: &str = "/run/runyard-seats";

/// The setting `max-concurrent-jobs` of a host's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    /// Worked out from the host's memory and CPUs (also when it is not set).
    Auto,
    /// This many (0: no limit).
    Fixed(u32),
}

pub fn setting(conf: &Conf) -> Result<Setting, String> {
    match conf
        .values
        .get("RUNYARD_MAX_CONCURRENT_JOBS")
        .map(|v| v.trim())
    {
        None | Some("auto") => Ok(Setting::Auto),
        Some(v) => v.parse().map(Setting::Fixed).map_err(|_| {
            format!(
                "RUNYARD_MAX_CONCURRENT_JOBS must be auto or a number (0 = no limit), not '{v}'"
            )
        }),
    }
}

/// The limit of a host with this file, `total` bytes of memory and `cpus` CPUs (0: not known).
pub fn limit_of(conf: &Conf, total: u64, cpus: u32) -> Result<u32, String> {
    Ok(match setting(conf)? {
        Setting::Fixed(n) => n,
        Setting::Auto => {
            runyard_scheduler::memory::auto_seats(total, cpus, &crate::config::tuning(conf))
        }
    })
}

/// The CPUs of this machine (0: not known).
pub fn cpus() -> u32 {
    crate::host::test_env("RUNYARD_CPUS")
        .and_then(|v| v.parse().ok())
        .or_else(|| {
            std::thread::available_parallelism()
                .ok()
                .and_then(|n| u32::try_from(n.get()).ok())
        })
        .unwrap_or(0)
}

/// The limit on this machine: the number set, or with auto what its memory and CPUs give.
pub fn limit(conf: &Conf) -> Result<u32, String> {
    limit_of(conf, crate::host::master::share::memory_total(), cpus())
}

/// The units that hold a seat now.
pub fn seats(host: &Host) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(host.p(SEAT_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_prefix("seat.")
                .map(String::from)
        })
        .collect();
    out.sort();
    out
}

/// The limit of the host under `host` (a test's root has its own /proc/meminfo and
/// /proc/cpuinfo; the real root is this machine).
pub fn limit_on(host: &Host, conf: &Conf) -> Result<u32, String> {
    if !host.is_fake() {
        return limit(conf);
    }
    let total = fs::read_to_string(host.p("/proc/meminfo"))
        .ok()
        .and_then(|t| crate::sys::parse_meminfo(&t))
        .map_or(0, |(_, total)| total);
    let cpus = fs::read_to_string(host.p("/proc/cpuinfo"))
        .map(|t| t.lines().filter(|l| l.starts_with("processor")).count())
        .unwrap_or(0);
    limit_of(conf, total, u32::try_from(cpus).unwrap_or(0))
}

pub struct Report {
    pub level: crate::cli::doctor::Level,
    pub detail: String,
}

pub fn doctor(host: &Host, conf: &Conf) -> Report {
    use crate::cli::doctor::Level;
    let max = match limit_on(host, conf) {
        Ok(m) => m,
        Err(e) => {
            return Report {
                level: Level::Warn,
                detail: format!(
                    "{e}; 2 is used until it is fixed: runyard config set max-concurrent-jobs <n>, or auto"
                ),
            };
        }
    };
    if max == 0 {
        return Report {
            level: Level::Ok,
            detail: "no limit on concurrent jobs (max-concurrent-jobs 0)".into(),
        };
    }
    let held = seats(host);
    let detail = format!(
        "{} of {max} (max-concurrent-jobs{}); a runner holding a seat is online and may take a job",
        held.len(),
        if setting(conf) == Ok(Setting::Auto) {
            " auto: from this host's memory and CPUs"
        } else {
            ""
        },
    );
    if held.len() > max as usize {
        return Report {
            level: Level::Fail,
            detail: format!(
                "{detail}; more seats than the limit ({}): runyard-master should not allow this. Admin: sudo systemctl restart runyard-master.service, then runyard doctor",
                held.join(" ")
            ),
        };
    }
    // Why free seats are not given (runyard-master, host/seats.rs `held-back`).
    if let Some((since, why)) = fs::read_to_string(host.p(format!("{SEAT_DIR}/held-back")))
        .ok()
        .and_then(|t| {
            let (a, b) = t.trim_end().split_once(' ')?;
            Some((a.parse::<i64>().ok()?, b.to_string()))
        })
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|x| x.as_secs() as i64)
            .unwrap_or(0);
        let mins = (now - since).max(0) / 60;
        let free = (max as usize).saturating_sub(held.len());
        return Report {
            level: if mins >= 15 { Level::Warn } else { Level::Ok },
            detail: format!(
                "{detail}; {free} free seat(s) held back for {mins} min, queued jobs wait on GitHub: {why}"
            ),
        };
    }
    Report {
        level: Level::Ok,
        detail,
    }
}
