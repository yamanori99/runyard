//! OS maintenance: `apt-get full-upgrade` in a quiet window, with the runners drained, and a
//! reboot only when an update requires it (/var/run/reboot-required), never during a job.
//! runyard-os-update.timer runs `runyard host os-update --scheduled` every 15 minutes; it
//! acts once per window, at this host's own start time in the window (hosts are staggered so that
//! they never reboot together), and only if packages need upgrading or a reboot is pending.
//!
//! - A job that runs past the end of the window: the cycle is skipped (runners started again,
//!   nothing upgraded) and tried in the next window.
//! - unattended-upgrades keeps installing security updates daily but never reboots (bootstrap
//!   sets Unattended-Upgrade::Automatic-Reboot "false"); while it runs, the cycle waits for the
//!   next 15-minute check instead of fighting it for the dpkg lock.
//! - After a reboot, runyard-wreck.timer checks that every enabled runner came back and
//!   records the result.
//! - Firmware (fwupd) is left to the admin.
//!
//! No GitHub credentials are needed.
//!
//! Settings (runyard config): os-update (on|off), maintenance-window (HH:MM-HH:MM, UTC, the
//! host's clock), maintenance-days (daily or mon,tue,...), maintenance-offset (auto or minutes).

use super::steps::Ui;
use crate::host::{Out, Paths, cmd, master::drain, retry, run, say, update::timers};
use crate::sys;
use std::fs;

pub const DEFAULT_WINDOW: &str = "18:00-21:00";

/// Minutes after midnight UTC, from "HH:MM".
fn hhmm(s: &str) -> Option<i64> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60 && h >= 0 && m >= 0).then_some(h * 60 + m)
}

/// (start, length) in minutes from "HH:MM-HH:MM"; the window may cross midnight.
pub fn parse_window(s: &str) -> Option<(i64, i64)> {
    let (a, b) = s.split_once('-')?;
    let (a, b) = (hhmm(a)?, hhmm(b)?);
    let len = (b - a).rem_euclid(1440);
    (len >= 30).then_some((a, len))
}

pub const DAYS: [&str; 7] = ["thu", "fri", "sat", "sun", "mon", "tue", "wed"]; // 1970-01-01 was a Thursday

pub fn parse_days(s: &str) -> Option<Vec<&'static str>> {
    let s = s.trim().to_ascii_lowercase();
    if s == "daily" {
        return Some(DAYS.to_vec());
    }
    let mut v = vec![];
    for d in s.split(',') {
        v.push(*DAYS.iter().find(|x| **x == d.trim())?);
    }
    (!v.is_empty()).then_some(v)
}

/// This host's start offset in the window: hosts named like node-alpha, node-beta, ... get 0, 20,
/// 40, ... minutes (so that no two reboot together); other names a stable value from the name.
pub fn auto_offset(host: &str, window_len: i64) -> i64 {
    const GREEK: [&str; 12] = [
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
        "lambda", "mu",
    ];
    let suffix = host.rsplit('-').next().unwrap_or(host);
    let idx = GREEK
        .iter()
        .position(|g| *g == suffix)
        .map(|i| i as i64)
        .unwrap_or_else(|| {
            host.bytes()
                .fold(0i64, |h, b| (h * 31 + b as i64) % 1_000_003)
                % 6
        });
    // Leave at least an hour of the window for the drain and the upgrade.
    (idx * 20) % (window_len - 60).max(1)
}

pub struct Plan {
    pub enabled: bool,
    pub window: String,
    pub days: String,
    pub start_min: i64,
    pub len_min: i64,
    pub offset_min: i64,
}

pub fn plan(conf: &sys::Conf, host: &str) -> Result<Plan, String> {
    let get = |k: &str, d: &str| {
        crate::config::value(conf, k)
            .cloned()
            .unwrap_or_else(|| d.to_string())
    };
    let enabled = match get("RUNYARD_OS_UPDATE", "on").as_str() {
        "on" => true,
        "off" => false,
        v => return Err(format!("os-update must be on or off, not '{v}'")),
    };
    let window = get("RUNYARD_MAINTENANCE_WINDOW", DEFAULT_WINDOW);
    let (start_min, len_min) = parse_window(&window).ok_or_else(|| {
        format!("maintenance-window must be HH:MM-HH:MM (UTC, at least 30 minutes), not '{window}'")
    })?;
    let days = get("RUNYARD_MAINTENANCE_DAYS", "daily");
    parse_days(&days).ok_or_else(|| {
        format!("maintenance-days must be daily or a list like sat,sun, not '{days}'")
    })?;
    let offset_min = match get("RUNYARD_MAINTENANCE_OFFSET", "auto").as_str() {
        "auto" => auto_offset(host, len_min),
        v => v
            .parse::<i64>()
            .ok()
            .filter(|m| *m >= 0 && *m < len_min)
            .ok_or_else(|| {
                format!(
                    "maintenance-offset must be auto or minutes below the window length, not '{v}'"
                )
            })?,
    };
    Ok(Plan {
        enabled,
        window,
        days,
        start_min,
        len_min,
        offset_min,
    })
}

/// The window that contains `now`, if any: (its id = start date, this host's start time, end).
pub fn window_at(pl: &Plan, now: i64) -> Option<(String, i64, i64)> {
    let day = now.div_euclid(86400);
    for d in [day, day - 1] {
        let start = d * 86400 + pl.start_min * 60;
        let end = start + pl.len_min * 60;
        let mine = start + pl.offset_min * 60;
        let wd = DAYS
            .get(d.rem_euclid(7) as usize)
            .copied()
            .unwrap_or_default();
        if now >= mine && now < end && parse_days(&pl.days).is_some_and(|v| v.contains(&wd)) {
            return Some((crate::host::format_time(start, "%Y-%m-%d"), mine, end));
        }
    }
    None
}

/// When this host's next cycle starts, after `now`.
pub fn next_start(pl: &Plan, now: i64) -> Option<i64> {
    let days = parse_days(&pl.days)?;
    let day = now.div_euclid(86400);
    // the day before too: an offset can put the start past midnight
    (day - 1..=day + 7)
        .filter(|d| {
            DAYS.get(d.rem_euclid(7) as usize)
                .is_some_and(|x| days.contains(x))
        })
        .map(|d| d * 86400 + (pl.start_min + pl.offset_min) * 60)
        .find(|t| *t > now)
}

pub fn epoch_now() -> i64 {
    now()
}

fn now() -> i64 {
    crate::host::test_env("RUNYARD_TEST_NOW")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(crate::host::unix_now)
}

fn boot_id() -> String {
    crate::host::test_env("RUNYARD_TEST_BOOT_ID").unwrap_or_else(|| {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap_or_default()
            .trim()
            .to_string()
    })
}

pub fn host() -> String {
    crate::host::test_env("RUNYARD_TEST_HOSTNAME").unwrap_or_else(crate::host::hostname)
}

/// The record of the last cycle: "time result detail".
pub fn record(p: &Paths, result: &str, detail: &str) {
    let _ = crate::host::mkdir_mode(&p.os_dir, 0o755);
    let line = format!(
        "{} {result} {detail}\n",
        crate::host::format_time(now(), "%Y-%m-%dT%H:%M:%SZ")
    );
    let _ = crate::host::write_atomic(&p.os_dir.join("last"), line.as_bytes(), 0o644);
    super::steps::append(&p.os_dir.join("history"), line.trim_end());
}

/// (time, result, detail) of the last cycle.
pub fn last(p: &Paths) -> Option<(String, String, String)> {
    let t = fs::read_to_string(p.os_dir.join("last")).ok()?;
    let mut w = t.trim().splitn(3, ' ');
    Some((
        w.next()?.to_string(),
        w.next()?.to_string(),
        w.next().unwrap_or("").to_string(),
    ))
}

/// When a cycle last succeeded (unix seconds), from the history.
pub fn last_ok(p: &Paths) -> Option<i64> {
    fs::read_to_string(p.os_dir.join("history"))
        .ok()?
        .lines()
        .rev()
        .find_map(|l| {
            let mut w = l.split_whitespace();
            let t = w.next()?;
            (w.next()? == "ok").then(|| parse_time(t)).flatten()
        })
}

/// "2026-12-12T03:04:05Z" to unix seconds.
fn parse_time(t: &str) -> Option<i64> {
    crate::host::master::demand::parse_expiry(&t.replace('T', " ").replace('Z', " UTC"))
}

fn pending(p: &Paths) -> Option<(String, i64)> {
    let t = fs::read_to_string(p.os_dir.join("pending-reboot")).ok()?;
    let mut w = t.split_whitespace();
    Some((w.next()?.to_string(), w.next()?.parse().ok()?))
}

/// A reboot was asked for in this boot, a moment ago: leave the stopped runners alone.
pub fn rebooting(p: &Paths) -> bool {
    pending(p).is_some_and(|(b, t)| b == boot_id() && now() - t < 600)
}

/// For runyard-wreck.timer: after the reboot, check that every enabled runner came back, and
/// record it. A reboot that did not happen within 10 minutes is recorded as failed (the
/// runners are started again by the recover check).
pub fn after_boot(p: &Paths, out: &mut dyn Out) {
    let Some((b, t)) = pending(p) else { return };
    if b == boot_id() {
        if now() - t >= 600 {
            let _ = fs::remove_file(p.os_dir.join("pending-reboot"));
            record(
                p,
                "failed",
                "the reboot asked for did not happen within 10 minutes; runners started again",
            );
            out.line("OS maintenance: the reboot did not happen; runners started again");
            let _ = drain::restore(p, out);
        }
        return;
    }
    // Came back: online, starting, or on standby (offline on purpose, waiting for a seat). Right
    // after a boot every runner is on standby until runyard-probe has checked the job network,
    // so a runner that is merely offline is not a failure; one in no such state is.
    let enabled = drain::units_enabled();
    let active = drain::units_active();
    let states = crate::host::master::seats::unit_states();
    let (mut online, mut starting, mut standby) = (0, 0, 0);
    let mut down: Vec<&String> = vec![];
    for u in &enabled {
        if active.contains(u) {
            online += 1;
        } else if states.get(u).map(String::as_str) == Some("activating") {
            starting += 1;
        } else if crate::host::master::seats::is_standby(u) {
            standby += 1;
        } else {
            down.push(u);
        }
    }
    let _ = fs::remove_file(p.os_dir.join("pending-reboot"));
    if down.is_empty() {
        record(
            p,
            "ok",
            &format!(
                "rebooted for updates; all {} runner(s) came back ({online} online, {starting} starting, {standby} on standby)",
                enabled.len()
            ),
        );
        out.line("OS maintenance: rebooted; every runner is back");
    } else {
        let names: Vec<&str> = down.iter().map(|s| s.as_str()).collect();
        record(
            p,
            "failed",
            &format!("rebooted for updates; NOT running: {}", names.join(" ")),
        );
        out.line(&format!(
            "OS maintenance: rebooted, but these runners are not running: {}",
            names.join(" ")
        ));
    }
}

pub struct Opts {
    pub scheduled: bool,
    pub drain_timeout: Option<u64>,
}

fn apt(args: &[&str]) -> std::process::Command {
    let mut c = std::process::Command::new("apt-get");
    c.args(["-o", "DPkg::Lock::Timeout=600", "-o", "Acquire::Retries=5"])
        .args(args)
        .env("DEBIAN_FRONTEND", "noninteractive")
        // needrestart lists, never restarts (runner services are excluded anyway).
        .env("NEEDRESTART_MODE", "l");
    c
}

/// Packages `full-upgrade` would install or upgrade.
fn upgradable(out: &mut dyn Out) -> Result<Vec<String>, String> {
    let mut lines = crate::host::Lines::default();
    let st = run(&mut apt(&["-s", "full-upgrade"]), &mut lines)?;
    if !st.success() {
        for l in &lines.0 {
            out.line(l);
        }
        return Err("apt-get -s full-upgrade failed".into());
    }
    Ok(lines
        .0
        .iter()
        .filter_map(|l| l.strip_prefix("Inst "))
        .filter_map(|l| l.split_whitespace().next().map(String::from))
        .collect())
}

/// An update or OS maintenance runs, or unattended-upgrades installs updates.
pub fn busy(p: &Paths) -> bool {
    sys::capture("systemctl", &["is-active", "-q", "runyard-update.service"]).ok
        || timers::lock_holder(p).is_some()
        || crate::host::unattended_upgrade_running()
}

pub fn main(o: Opts) -> i32 {
    let p = Paths::get();
    let testing = crate::host::testing();
    if !testing && !sys::is_root() {
        crate::out::error("runyard: host os-update must run as root (sudo)");
        return 1;
    }
    let conf = match fs::read_to_string(&p.conf) {
        Ok(t) => sys::Conf::parse(&t),
        Err(e) => {
            crate::out::error(&format!("runyard: cannot read {}: {e}", p.conf.display()));
            return 1;
        }
    };
    let h = host();
    let pl = match plan(&conf, &h) {
        Ok(x) => x,
        Err(e) => {
            crate::out::error(&format!("runyard: {e}"));
            record(&p, "failed", &format!("invalid setting: {e}"));
            return 1;
        }
    };
    let t = now();
    let (window_id, end) = if o.scheduled {
        let Some((id, _mine, end)) = window_at(&pl, t) else {
            return 0;
        };
        // First runyard itself (setting channel, host/update/channel.rs), then the OS: a new build of
        // runyard is installed by an update of its own, and the OS updates wait for the next
        // check (they do not run while it does).
        if !busy(&p)
            && matches!(
                super::channel::run(&p, &conf, &id, Some(end), &mut |l| say(l)),
                super::channel::Outcome::Started
            )
        {
            return 0;
        }
        if !pl.enabled {
            return 0;
        }
        if fs::read_to_string(p.os_dir.join("done")).is_ok_and(|d| d.trim() == id) {
            return 0;
        }
        (id, end)
    } else {
        // By hand: now, with the drain limited by --drain-timeout (default one hour).
        (
            "manual".to_string(),
            t + o.drain_timeout.unwrap_or(3600) as i64,
        )
    };
    if sys::capture("systemctl", &["is-active", "-q", "runyard-update.service"]).ok
        || timers::lock_holder(&p).is_some()
    {
        say("runyard: an update or OS maintenance is running; trying again at the next check");
        return 0;
    }
    if crate::host::unattended_upgrade_running() {
        say(
            "runyard: unattended-upgrades is installing updates; trying again at the next check (15 minutes)",
        );
        return 0;
    }
    crate::host::guard_signals();
    let lock = match timers::take_lock(&p) {
        Ok(l) => l,
        Err(pid) => {
            say(&format!(
                "runyard: PID {pid} holds the update lock; trying again later"
            ));
            return 0;
        }
    };
    let log = p.log_dir.join(format!(
        "os-update-{}.log",
        crate::host::now_utc("%Y%m%dT%H%M%SZ")
    ));
    let mut ui = Ui::new(&log, false);
    ui.header(&format!(
        "OS maintenance {h} (window {} UTC, {})",
        pl.window, pl.days
    ));
    let mark_done = |p: &Paths| {
        let _ = crate::host::mkdir_mode(&p.os_dir, 0o755);
        let _ = fs::write(p.os_dir.join("done"), format!("{window_id}\n"));
    };
    let mut pkgs: Vec<String> = vec![];
    let mut reboot = false;
    let rc = (|| -> Result<(), i32> {
        ui.step("apt update", false, |s| {
            retry(
                3,
                crate::host::secs_or("RUNYARD_RETRY_DELAY", 10.0),
                s,
                || apt(&["update"]),
            )?;
            super::preflight::dpkg(s)
        })?;
        ui.step("look for upgrades", false, |s| {
            pkgs = upgradable(s)?;
            reboot = p.reboot_required.exists();
            s.note(&format!(
                "{} package(s) to upgrade{}",
                pkgs.len(),
                if reboot { "; a reboot is pending" } else { "" }
            ));
            Ok(())
        })?;
        if pkgs.is_empty() && !reboot {
            record(&p, "ok", "up to date; nothing to do");
            mark_done(&p);
            return Ok(());
        }
        let left = end - now();
        if o.scheduled && left < 120 {
            record(&p, "skipped", "too little of the window left");
            return Ok(());
        }
        let r = ui.step(
            "drain runners (wait for running jobs, then stop)",
            true,
            |s| {
                drain::set_state(&p, "OS maintenance: draining");
                drain::drain_all(&p, left as u64, false, "", s)
            },
        );
        if r.is_err() && crate::host::interrupted().is_none() {
            // A job ran past the window: skip this cycle, the next window tries again.
            let mut lines = crate::host::Lines::default();
            let _ = drain::restore(&p, &mut lines);
            for l in lines.0 {
                ui.both(&format!("  {l}"));
            }
            let why = if o.scheduled {
                "a job ran past the end of the window"
            } else {
                "a job did not finish within --job-wait"
            };
            record(
                &p,
                "skipped",
                &format!("{why}; runners started again, nothing upgraded"),
            );
            return Ok(());
        }
        r?;
        drain::set_state(&p, "OS maintenance: upgrading");
        if !pkgs.is_empty() {
            ui.step("apt full-upgrade", false, |s| {
                let mut c = apt(&[
                    "-y",
                    "-o",
                    "Dpkg::Options::=--force-confdef",
                    "-o",
                    "Dpkg::Options::=--force-confold",
                    "full-upgrade",
                ]);
                crate::host::run_ok(&mut c, s)?;
                s.note(&format!("{} package(s) upgraded", pkgs.len()));
                Ok(())
            })?;
        }
        if p.reboot_required.exists() {
            let why = fs::read_to_string(format!("{}.pkgs", p.reboot_required.display()))
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            ui.step(
                "reboot (runners stay stopped until it is done)",
                false,
                |s| {
                    let _ = crate::host::mkdir_mode(&p.os_dir, 0o755);
                    fs::write(
                        p.os_dir.join("pending-reboot"),
                        format!("{} {}\n", boot_id(), now()),
                    )
                    .map_err(|e| e.to_string())?;
                    drain::set_state(&p, "OS maintenance: rebooting");
                    record(
                        &p,
                        "rebooting",
                        &format!(
                            "{} package(s) upgraded; reboot required by: {}",
                            pkgs.len(),
                            if why.is_empty() { "?" } else { &why }
                        ),
                    );
                    mark_done(&p);
                    if let Err(e) = crate::host::run_ok(&mut cmd("systemctl", &["reboot"]), s) {
                        let _ = fs::remove_file(p.os_dir.join("pending-reboot"));
                        record(&p, "failed", &format!("systemctl reboot failed: {e}"));
                        return Err(e);
                    }
                    Ok(())
                },
            )?;
            return Ok(());
        }
        ui.step("start runners again", true, |s| {
            drain::restore(&p, s).map_err(|bad| format!("not running: {}", bad.join(" ")))
        })?;
        record(
            &p,
            "ok",
            &format!("{} package(s) upgraded; no reboot needed", pkgs.len()),
        );
        mark_done(&p);
        Ok(())
    })()
    .err()
    .unwrap_or(0);
    if rc != 0 && crate::host::interrupted().is_none() && last(&p).is_none_or(|l| l.1 != "failed") {
        record(
            &p,
            "failed",
            &format!("a step failed; see {}", log.display()),
        );
    }
    // Rebooting: the runners stay stopped; the recover check after the boot finishes the record.
    let rc = if rebooting(&p) {
        rc
    } else {
        super::bootstrap::finish(&p, &mut ui, rc, None, "OS maintenance")
    };
    drop(lock);
    rc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_start_is_on_a_day_of_the_plan_at_this_hosts_minute() {
        let pl = |days: &str| Plan {
            enabled: true,
            window: "18:00-21:00".into(),
            days: days.into(),
            start_min: 18 * 60,
            len_min: 180,
            offset_min: 20,
        };
        let at = 18 * 3600 + 20 * 60;
        // day 0 is a Thursday, day 2 a Saturday
        assert_eq!(next_start(&pl("daily"), 0), Some(at));
        assert_eq!(next_start(&pl("daily"), at), Some(86400 + at));
        assert_eq!(next_start(&pl("sat"), 0), Some(2 * 86400 + at));
        assert_eq!(next_start(&pl("sat"), 2 * 86400 + at), Some(9 * 86400 + at));
    }

    #[test]
    fn the_last_success_from_the_history() {
        let d = std::env::temp_dir().join(format!("runyard-os-ok-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let _ = fs::create_dir_all(&d);
        let mut p = Paths::get();
        p.os_dir = d.clone();
        assert_eq!(last_ok(&p), None);
        let _ = fs::write(
            d.join("history"),
            "1970-01-02T00:00:00Z ok up to date\n1970-01-03T00:00:00Z skipped too little\n1970-01-04T00:00:00Z failed a step\n",
        );
        assert_eq!(last_ok(&p), Some(86400));
        let _ = fs::remove_dir_all(&d);
    }

    fn pl(window: &str, days: &str, offset: i64) -> Plan {
        let (s, l) = parse_window(window).unwrap();
        Plan {
            enabled: true,
            window: window.into(),
            days: days.into(),
            start_min: s,
            len_min: l,
            offset_min: offset,
        }
    }

    #[test]
    fn windows() {
        assert_eq!(parse_window("18:00-21:00"), Some((1080, 180)));
        assert_eq!(parse_window("22:00-02:00"), Some((1320, 240)));
        assert_eq!(parse_window("18:00-18:10"), None);
        assert_eq!(parse_window("25:00-02:00"), None);
        // 2026-12-11 (a Friday) 18:30 UTC
        let t = 1_797_013_800;
        assert_eq!(
            crate::host::format_time(t, "%Y-%m-%d %H:%M"),
            "2026-12-11 18:30"
        );
        let p = pl("18:00-21:00", "daily", 20);
        assert_eq!(window_at(&p, t).map(|w| w.0), Some("2026-12-11".into()));
        let late = pl("18:00-21:00", "daily", 40);
        assert!(window_at(&late, t).is_none(), "before this host's start");
        assert!(window_at(&pl("18:00-21:00", "sat,sun", 0), t).is_none());
        assert!(window_at(&pl("18:00-21:00", "fri", 0), t).is_some());
        // crossing midnight: 01:00 belongs to the window that started the day before
        let p2 = pl("22:00-02:00", "daily", 0);
        assert_eq!(
            window_at(&p2, t + 6 * 3600 + 1800).map(|w| w.0),
            Some("2026-12-11".into())
        );
    }

    #[test]
    fn stagger() {
        assert_eq!(auto_offset("node-alpha", 180), 0);
        assert_eq!(auto_offset("node-beta", 180), 20);
        assert_eq!(auto_offset("node-zeta", 180), 100);
        assert!(auto_offset("other", 180) < 120);
    }
}
