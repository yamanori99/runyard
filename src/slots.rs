//! Job slots: the host-wide limit on concurrent jobs kept by the hooks (host/hooks.rs).
//! A slot is in use while some process holds flock(2) on /var/lib/runyard/slots/slot-<n>; the
//! hooks record who holds or waits for one in /var/lib/runyard/jobs/ (held-<user>,
//! waiting-<user>). The records are informational; the locks are what counts.

use crate::sys::{Conf, Host};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

pub const SLOT_DIR: &str = "/var/lib/runyard/slots";
pub const JOB_DIR: &str = "/var/lib/runyard/jobs";
pub const MAX_FILES: u32 = 16;
const HOLDER_MARK: &str = "runyard-slot-holder";

pub fn limit(conf: &Conf) -> Result<u32, String> {
    match conf.values.get("RUNYARD_MAX_CONCURRENT_JOBS") {
        None => Ok(2),
        Some(v) => v.parse().map_err(|_| {
            format!("RUNYARD_MAX_CONCURRENT_JOBS must be a number (0 = no limit), not '{v}'")
        }),
    }
}

/// Is the slot file locked by some process? None if it cannot be determined.
fn locked(path: &PathBuf) -> Option<bool> {
    let f = fs::File::open(path).ok()?;
    // SAFETY: flock on a descriptor we own; released when `f` is dropped.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if r == 0 {
        Some(false)
    } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) {
        Some(true)
    } else {
        None
    }
}

fn cmdline(host: &Host, pid: &str) -> Option<String> {
    if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    fs::read(host.p(format!("/proc/{pid}/cmdline")))
        .ok()
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
}

/// A held-<user> or waiting-<user> record.
#[derive(Debug, Clone)]
pub struct Record {
    pub user: String,
    pub slot: Option<String>,
    pub since: String,
    /// The recorded process still exists (and, for a holder, is the holder).
    pub live: bool,
}

pub fn records(host: &Host, kind: &str) -> Vec<Record> {
    let mut out = vec![];
    let Ok(rd) = fs::read_dir(host.p(JOB_DIR)) else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(user) = name.strip_prefix(&format!("{kind}-")) else {
            continue;
        };
        // The directory is writable by every runner user: no links, no FIFOs.
        let text = crate::instance::read_untrusted(&e.path(), 4096).unwrap_or_default();
        let w: Vec<&str> = text.split_whitespace().collect();
        let pid = w.first().copied().unwrap_or("").to_string();
        let (slot, since) = if kind == "held" {
            (
                w.get(1).map(|s| s.to_string()),
                w.get(3).copied().unwrap_or("?"),
            )
        } else {
            (None, w.get(1).copied().unwrap_or("?"))
        };
        let cl = cmdline(host, &pid);
        let live = match kind {
            "held" => cl.is_some_and(|c| c.contains(HOLDER_MARK)),
            _ => cl.is_some_and(|c| c.contains("job-started")),
        };
        out.push(Record {
            user: user.to_string(),
            slot,
            since: since.to_string(),
            live,
        });
    }
    out.sort_by(|a, b| a.user.cmp(&b.user));
    out
}

/// When this user's job is waiting for a slot: since when.
pub fn waiting_since(host: &Host, user: &str) -> Option<String> {
    records(host, "waiting")
        .into_iter()
        .find(|r| r.user == user && r.live)
        .map(|r| r.since)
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
                    "{e}; the hooks use 2 until it is fixed: runyard config set max-concurrent-jobs <n>"
                ),
            };
        }
    };
    if max == 0 {
        return Report {
            level: Level::Ok,
            detail: "no limit on concurrent jobs (RUNYARD_MAX_CONCURRENT_JOBS=0)".into(),
        };
    }
    let eff = max.min(MAX_FILES);
    let mut problems = vec![];
    let mut unknown = vec![];
    let mut in_use = vec![];
    for n in 1..=eff {
        let p = host.p(format!("{SLOT_DIR}/slot-{n}"));
        if !p.exists() {
            problems.push(format!(
                "slot file {SLOT_DIR}/slot-{n} is missing (jobs run without the limit; restore it with runyard update --host <this host> --full from your machine)"
            ));
            continue;
        }
        match locked(&p) {
            Some(true) => in_use.push(n.to_string()),
            Some(false) => {}
            None => unknown.push(n.to_string()),
        }
    }
    if !host.p(JOB_DIR).is_dir() {
        problems.push(format!(
            "{JOB_DIR} is missing (jobs run without the limit; restore it with runyard update --host <this host> --full from your machine)"
        ));
    }
    let held = records(host, "held");
    let live: Vec<&Record> = held.iter().filter(|r| r.live).collect();
    let stale: Vec<&Record> = held.iter().filter(|r| !r.live).collect();
    let mut detail = format!(
        "limit {max} concurrent job(s) (max-concurrent-jobs{}); {} of {eff} in use",
        if conf.values.contains_key("RUNYARD_MAX_CONCURRENT_JOBS") {
            ""
        } else {
            " not set, default"
        },
        in_use.len()
    );
    if !live.is_empty() {
        let who: Vec<String> = live
            .iter()
            .map(|r| format!("{} (slot {})", r.user, r.slot.as_deref().unwrap_or("?")))
            .collect();
        detail.push_str(&format!(" by {}", who.join(", ")));
    }
    let waiting: Vec<String> = records(host, "waiting")
        .into_iter()
        .filter(|r| r.live)
        .map(|r| format!("{} since {}", r.user, r.since))
        .collect();
    if !waiting.is_empty() {
        detail.push_str(&format!("; waiting: {}", waiting.join(", ")));
    }
    if max > MAX_FILES {
        problems.push(format!(
            "the limit is above {MAX_FILES}; the hooks use {MAX_FILES}"
        ));
    }
    // A locked slot that no live holder claims: held by something else (a leak).
    let claimed: Vec<&str> = live.iter().filter_map(|r| r.slot.as_deref()).collect();
    let leaked: Vec<&String> = in_use
        .iter()
        .filter(|n| !claimed.contains(&n.as_str()))
        .collect();
    if !leaked.is_empty() {
        problems.push(format!(
            "slot(s) {} held by a process that is not a job's slot holder; find it with: sudo fuser -v {SLOT_DIR}/slot-<n>",
            leaked.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    if !stale.is_empty() {
        detail.push_str(&format!(
            "; stale record(s) of {} (holder gone, so the slot is free; removed at that runner's next job)",
            stale.iter().map(|r| r.user.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    if !problems.is_empty() {
        return Report {
            level: Level::Warn,
            detail: format!("{detail}; {}", problems.join("; ")),
        };
    }
    if !unknown.is_empty() {
        return Report {
            level: Level::Unknown,
            detail: format!(
                "{detail}; could not determine whether slot(s) {} are in use",
                unknown.join(", ")
            ),
        };
    }
    Report {
        level: Level::Ok,
        detail,
    }
}
