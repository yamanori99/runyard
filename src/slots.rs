//! The host-wide limit on concurrent jobs (max-concurrent-jobs). Since 0.19 the seats keep it
//! (host/seats.rs: a runner is online only while it holds one of `limit` seats, recorded as
//! /run/runyard-seats/seat.<unit>); this module reads the limit and reports the seats for
//! `status` and `doctor`. Before 0.19 job slots (flock on /var/lib/runyard/slots/slot-<n>, held
//! by a process per job) kept it a second time.

use crate::sys::{Conf, Host};
use std::fs;

pub const SEAT_DIR: &str = "/run/runyard-seats";

pub fn limit(conf: &Conf) -> Result<u32, String> {
    match conf.values.get("RUNYARD_MAX_CONCURRENT_JOBS") {
        None => Ok(2),
        Some(v) => v.parse().map_err(|_| {
            format!("RUNYARD_MAX_CONCURRENT_JOBS must be a number (0 = no limit), not '{v}'")
        }),
    }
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

pub struct Report {
    pub level: crate::cli::doctor::Level,
    pub detail: String,
}

pub fn doctor(host: &Host, conf: &Conf) -> Report {
    use crate::cli::doctor::Level;
    let max = match limit(conf) {
        Ok(m) => m,
        Err(e) => {
            return Report {
                level: Level::Warn,
                detail: format!(
                    "{e}; 2 is used until it is fixed: runyard config set max-concurrent-jobs <n>"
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
        if conf.values.contains_key("RUNYARD_MAX_CONCURRENT_JOBS") {
            ""
        } else {
            ", not set: the default"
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
