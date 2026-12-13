//! When each runner was last online, so that none stays on standby until GitHub removes it.
//!
//! GitHub removes a self-hosted runner that has not connected for 14 days. Seats keep runners
//! offline while others take the jobs, so a runner of a quiet repository could stay on standby
//! that long. runyard-master records, for every runner online, the time it was seen (unix
//! seconds, at most once an hour, in /var/lib/runyard/seen/<unit>; dropped after 60 days; one
//! never seen counts from the first record, `.since`); a runner on standby for
//! runyard_scheduler::seats::KEEPALIVE (7 days) gets a seat for a while (the decision `Keepalive`).
//! `doctor` warns at 10 days and fails at 12.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Days offline from which doctor warns, and fails (GitHub removes the runner at 14).
pub const WARN_DAYS: u64 = 10;
pub const FAIL_DAYS: u64 = 12;

/// A record is written again only when it is older than this.
const EVERY: i64 = 3600;

pub fn dir(var_lib: &Path) -> PathBuf {
    var_lib.join("seen")
}

/// When the unit was last seen online (unix seconds), if runyard has seen it.
pub fn seen(d: &Path, unit: &str) -> Option<i64> {
    if !crate::instance::valid_unit(unit) {
        return None;
    }
    fs::read_to_string(d.join(unit)).ok()?.trim().parse().ok()
}

/// A record this old belongs to a runner GitHub removed long ago (or one removed here): dropped.
const FORGET: i64 = 60 * 86400;

/// When runyard began to record (unix seconds): a runner never seen online counts as offline
/// since then, so that installing this version moves no seat by itself.
const SINCE: &str = ".since";

fn since(d: &Path) -> Option<i64> {
    fs::read_to_string(d.join(SINCE)).ok()?.trim().parse().ok()
}

/// Record the units online now, and drop records older than FORGET.
pub fn mark(d: &Path, online: &[String], now: i64) {
    let _ = crate::host::mkdir_mode(d, 0o755);
    if since(d).is_none() {
        let _ = crate::host::write_atomic(&d.join(SINCE), format!("{now}\n").as_bytes(), 0o644);
    }
    for u in online {
        if !crate::instance::valid_unit(u) {
            continue;
        }
        if seen(d, u).is_some_and(|t| now - t < EVERY && t <= now) {
            continue;
        }
        let _ = crate::host::write_atomic(&d.join(u), format!("{now}\n").as_bytes(), 0o644);
    }
    if let Ok(entries) = fs::read_dir(d) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == SINCE {
                continue;
            }
            if seen(d, &name).is_none_or(|t| now - t > FORGET) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// Seconds since each waiter was last online. One never seen online counts from when runyard
/// began to record; `u64::MAX` if it has not (no record can be kept: it gets its turn).
pub fn offline(d: &Path, waiters: &[String], now: i64) -> BTreeMap<String, u64> {
    let start = since(d);
    waiters
        .iter()
        .map(|u| {
            let off = seen(d, u)
                .or(start)
                .map_or(u64::MAX, |t| now.saturating_sub(t).max(0) as u64);
            (u.clone(), off)
        })
        .collect()
}

/// For doctor: runners not online now that have been offline for WARN_DAYS or longer, as
/// (unit, days), the longest first.
pub fn overdue(d: &Path, offline_units: &[String], now: i64) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = offline_units
        .iter()
        .filter_map(|u| {
            let t = seen(d, u)?;
            let days = (now.saturating_sub(t).max(0) / 86400) as u64;
            (days >= WARN_DAYS).then(|| (u.clone(), days))
        })
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_written_hourly_and_pruned() {
        let d = std::env::temp_dir().join(format!("runyard-seen-a-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let a = "runyard-runner@example.a.1.service".to_string();
        let b = "runyard-runner@example.b.1.service".to_string();
        mark(&d, std::slice::from_ref(&a), 1000);
        assert_eq!(seen(&d, &a), Some(1000));
        mark(&d, std::slice::from_ref(&a), 1000 + EVERY - 1);
        assert_eq!(seen(&d, &a), Some(1000));
        mark(&d, std::slice::from_ref(&a), 1000 + EVERY);
        assert_eq!(seen(&d, &a), Some(1000 + EVERY));
        let off = offline(&d, &[a.clone(), b.clone()], 1000 + EVERY + 86400);
        assert_eq!(off[&a], 86400);
        // never seen: offline since the first record
        assert_eq!(off[&b], EVERY as u64 + 86400);
        let _ = fs::remove_file(d.join(SINCE));
        assert_eq!(offline(&d, std::slice::from_ref(&b), 5)[&b], u64::MAX);
        // records older than 60 days go; the start stays
        mark(&d, std::slice::from_ref(&b), 1000 + EVERY + FORGET + 1);
        assert_eq!(seen(&d, &a), None);
        assert!(seen(&d, &b).is_some());
        assert!(since(&d).is_some());
        // a name that is not a unit is never read
        assert_eq!(seen(&d, "../x"), None);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn doctor_sees_runners_offline_ten_days_or_more() {
        let d = std::env::temp_dir().join(format!("runyard-seen-b-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let a = "runyard-runner@example.a.1.service".to_string();
        let b = "runyard-runner@example.b.1.service".to_string();
        mark(&d, &[a.clone(), b.clone()], 0);
        let now = 11 * 86400;
        let _ = crate::host::write_atomic(&d.join(&b), b"86400\n", 0o644);
        assert_eq!(
            overdue(&d, &[a.clone(), b.clone()], now),
            vec![(a.clone(), 11), (b.clone(), 10)]
        );
        assert_eq!(overdue(&d, &[a], 9 * 86400), vec![]);
        let _ = fs::remove_dir_all(&d);
    }
}
