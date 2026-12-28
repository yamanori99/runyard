//! `runyard status --all`: every host of the declaration, one line each.
//!
//! Each host says its [`Summary`] (`runyard status --summary`), made from the same look as its own
//! `status`. It is asked without sudo and without a terminal, all hosts at the same time, so no
//! password is asked once per host. A host that does not answer, or not enough, has its line all
//! the same: it stops nothing, and it never reads as ok.

use crate::cli::status::Summary;
use crate::report::{Check, Event, Level, Report};
use crate::run::Captured;
use std::process::Output;
use std::time::Duration;

/// What the hosts are asked.
const ASK: &str = "runyard status --summary";

/// How a host is, by the first of these that fits; its line names the others too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// ssh did not get in, or nothing came back in time.
    Unreachable,
    /// Something that should run does not.
    Problem,
    /// It answered, but not enough to tell.
    Unknown,
    RebootPending,
    Ok,
}

impl Kind {
    fn level(self) -> Level {
        match self {
            Kind::Unreachable | Kind::Problem => Level::Fail,
            Kind::Unknown => Level::Unknown,
            Kind::RebootPending => Level::Warn,
            Kind::Ok => Level::Ok,
        }
    }

    /// Nothing is wrong. A pending reboot is no fault: OS maintenance does it, unless it is off.
    fn well(self) -> bool {
        matches!(self, Kind::Ok | Kind::RebootPending)
    }
}

/// A host's kind and what its line says after its name.
pub type Line = (Kind, String);

pub fn run() -> Result<i32, String> {
    let (_, fleet, note) = crate::cli::sync::load(None)?;
    let limit = fleet.status_timeout;
    let lines: Vec<Line> = std::thread::scope(|s| {
        let asked: Vec<_> = fleet
            .hosts
            .iter()
            .map(|h| s.spawn(move || ask(&h.name, limit)))
            .collect();
        asked
            .into_iter()
            .map(|t| {
                t.join()
                    .unwrap_or_else(|_| unknown("internal error while asking it"))
            })
            .collect()
    });
    let mut rp = Report::stdout(false);
    if let Some(n) = note {
        rp.warn(&n);
    }
    let well = lines.iter().all(|(k, _)| k.well());
    rp.emit(Event::Hosts {
        hosts: fleet
            .hosts
            .iter()
            .zip(lines)
            .map(|(h, (kind, detail))| Check {
                level: kind.level(),
                name: h.name.clone(),
                detail,
            })
            .collect(),
    });
    rp.flush();
    Ok(i32::from(!well))
}

fn unknown(why: &str) -> Line {
    (Kind::Unknown, format!("unknown: {why}"))
}

fn ask(host: &str, limit: Duration) -> Line {
    match Captured::ssh_within(host, ASK, limit).and_then(|c| c.output_within(limit)) {
        Ok(Some(o)) => read(&o),
        Ok(None) => (
            Kind::Unreachable,
            format!("unreachable: no answer within {} s", limit.as_secs()),
        ),
        Err(e) => unknown(&e),
    }
}

/// What a host's answer means.
fn read(o: &Output) -> Line {
    let err = String::from_utf8_lossy(&o.stderr);
    let last = err
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("no reason given");
    match o.status.code() {
        Some(0) => {}
        // ssh's own exit
        Some(255) => return (Kind::Unreachable, format!("unreachable: {}", reason(last))),
        Some(127) => return unknown("runyard is not installed there"),
        // clap's exit for an argument it does not know
        Some(2) if err.contains("--summary") => {
            return unknown("its runyard is too old for this list");
        }
        _ => return unknown(last),
    }
    // the login shell may write lines of its own before
    let out = String::from_utf8_lossy(&o.stdout);
    let Some(v) = out
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
    else {
        return unknown("its answer could not be read");
    };
    if v.get("schema").and_then(serde_json::Value::as_u64) != Some(Summary::SCHEMA) {
        return unknown(
            "its runyard answers in another form; update runyard here (runyard update)",
        );
    }
    match serde_json::from_value::<Summary>(v) {
        Ok(s) => judge(&s),
        Err(e) => unknown(&format!("its answer could not be read: {e}")),
    }
}

/// The reason in ssh's last line: "ssh: connect to host h port 22: Connection refused" gives
/// "connection refused".
fn reason(line: &str) -> String {
    let r = line.rsplit(": ").next().unwrap_or(line);
    let r = r.trim_end_matches('.');
    let mut c = r.chars();
    c.next()
        .map(|f| f.to_lowercase().chain(c).collect())
        .unwrap_or_default()
}

/// Faults named in the line; the rest are counted (`status --host` shows them all).
const NAMED: usize = 3;

pub fn judge(s: &Summary) -> Line {
    let mut parts = vec![];
    if !s.faults.is_empty() {
        let mut t = s
            .faults
            .iter()
            .take(NAMED)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if s.faults.len() > NAMED {
            t.push_str(&format!(" and {} more", s.faults.len() - NAMED));
        }
        parts.push(format!("problem: {t}"));
    }
    if !s.undetermined.is_empty() {
        parts.push(format!("unknown: {}", s.undetermined.join(", ")));
    }
    if s.reboot_pending {
        parts.push(match (s.os_update, s.next_window) {
            (false, _) => "reboot pending, by hand (os-update is off)".to_string(),
            (true, Some(t)) => format!("reboot pending, next window {}", day_and_time(t)),
            (true, None) => "reboot pending".to_string(),
        });
    }
    let kind = if !s.faults.is_empty() {
        Kind::Problem
    } else if !s.undetermined.is_empty() {
        Kind::Unknown
    } else if s.reboot_pending {
        Kind::RebootPending
    } else {
        parts.push(match (s.runners, s.busy) {
            (0, _) => "no runners".to_string(),
            (n, busy) => {
                let n = crate::report::count(n, "runner", "runners");
                match busy {
                    Some(0) => n,
                    Some(b) => format!("{n}, {b} busy"),
                    None => format!("{n}, jobs not readable without sudo"),
                }
            }
        });
        Kind::Ok
    };
    if let Some(m) = &s.maintenance {
        parts.push(m.clone());
    }
    (kind, parts.join("; "))
}

/// "Sat 18:00 UTC": a window is less than eight days away.
fn day_and_time(t: i64) -> String {
    let day = crate::host::update::osupdate::DAYS
        .get(t.div_euclid(86400).rem_euclid(7) as usize)
        .copied()
        .unwrap_or_default();
    let mut c = day.chars();
    let day: String = c
        .next()
        .map(|f| f.to_ascii_uppercase())
        .into_iter()
        .chain(c)
        .collect();
    format!("{day} {}", crate::host::format_time(t, "%H:%M UTC"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn well() -> Summary {
        Summary {
            schema: Summary::SCHEMA,
            runners: 4,
            busy: Some(1),
            maintenance: None,
            faults: vec![],
            undetermined: vec![],
            reboot_pending: false,
            os_update: true,
            next_window: Some(2 * 86400 + 18 * 3600), // 1970-01-03, a Saturday
        }
    }

    #[test]
    fn a_host_has_one_kind_and_its_line_names_the_rest() {
        assert_eq!(judge(&well()), (Kind::Ok, "4 runners, 1 busy".into()));
        let mut s = well();
        s.reboot_pending = true;
        assert_eq!(
            judge(&s),
            (
                Kind::RebootPending,
                "reboot pending, next window Sat 18:00 UTC".into()
            )
        );
        s.undetermined = vec!["x".into()];
        assert_eq!(judge(&s).0, Kind::Unknown);
        s.faults = (1..=5).map(|n| format!("o/r #{n} failed")).collect();
        assert_eq!(
            judge(&s),
            (
                Kind::Problem,
                "problem: o/r #1 failed, o/r #2 failed, o/r #3 failed and 2 more; unknown: x; reboot pending, next window Sat 18:00 UTC".into()
            )
        );
    }

    #[test]
    fn a_reboot_that_nothing_will_do_says_so() {
        let mut s = well();
        s.reboot_pending = true;
        s.os_update = false;
        assert_eq!(judge(&s).1, "reboot pending, by hand (os-update is off)");
    }

    #[test]
    fn the_reason_is_the_end_of_sshs_line() {
        assert_eq!(
            reason("ssh: connect to host host-a port 22: Connection refused"),
            "connection refused"
        );
        assert_eq!(
            reason("Host key verification failed."),
            "host key verification failed"
        );
    }
}
