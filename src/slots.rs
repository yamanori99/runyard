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
    pub level: crate::doctor::Level,
    pub detail: String,
}

pub fn doctor(host: &Host, conf: &Conf) -> Report {
    use crate::doctor::Level;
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
        "limit {max} concurrent job(s) (max-concurrent-jobs{}); {} of {max} seats held, so at most {} job(s) can run now",
        if conf.values.contains_key("RUNYARD_MAX_CONCURRENT_JOBS") {
            ""
        } else {
            " not set, default"
        },
        held.len(),
        held.len().min(max as usize),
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
    Report {
        level: Level::Ok,
        detail,
    }
}
