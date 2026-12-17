//! `runyard config list|get|set`: the host's settings in /etc/runyard/runyard.conf.
//! Values are checked before they are written; the file is replaced in one rename and keeps its
//! owner and mode. The hooks read the file at the start of every job, so a change applies to the
//! next job without restarting anything; jobs that are running are not affected.
use crate::sys::{self, Host};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

pub struct Key {
    pub name: &'static str,
    pub var: &'static str,
    pub default: &'static str,
    pub min: u64,
    pub max: u64,
    pub kind: Kind,
    pub about: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A whole number between min and max.
    Number,
    OnOff,
    /// HH:MM-HH:MM (UTC).
    Window,
    /// daily, or days like sat,sun.
    Days,
    /// auto, or minutes.
    Offset,
    /// Comma-separated runner labels.
    Labels,
    /// auto, off, or a size like 6G.
    Memory,
    /// none, or service:reason,... (host/inventory.rs).
    Services,
    /// none, or CIDR:reason,... (host/network.rs).
    Networks,
    /// release, dev or off (host/update/channel.rs).
    Channel,
    /// shared or isolated (host/netns.rs).
    JobNetwork,
}

pub const KEYS: &[Key] = &[
    Key {
        name: "max-concurrent-jobs",
        var: "RUNYARD_MAX_CONCURRENT_JOBS",
        default: "2",
        min: 0,
        max: 16,
        kind: Kind::Number,
        about: "jobs that may run at the same time on this host, over all runners (0 = no limit)",
    },
    Key {
        name: "min-free-gib",
        var: "RUNYARD_MIN_FREE_GIB",
        default: "20",
        min: 1,
        max: 10000,
        kind: Kind::Number,
        about: "free disk space (GiB) a job needs to start",
    },
    Key {
        name: "memory-per-job",
        var: "RUNYARD_MEMORY_PER_JOB",
        default: "auto",
        min: 0,
        max: 0,
        kind: Kind::Memory,
        about: "memory a job may use, enforced by the host: auto ((host memory - reserve) / max-concurrent-jobs), a size like 6G or 4096M, or off (no division)",
    },
    Key {
        name: "allow-networks",
        var: "RUNYARD_ALLOW_NETWORKS",
        default: "none",
        min: 0,
        max: 0,
        kind: Kind::Networks,
        about: "address ranges on the LAN that jobs may reach, each with a reason: CIDR:reason,... (none: the internet only)",
    },
    Key {
        name: "job-network",
        var: "RUNYARD_JOB_NETWORK",
        default: "shared",
        min: 0,
        max: 0,
        kind: Kind::JobNetwork,
        about: "shared: jobs use the host's network stack (localhost is the host's), within the access lists; isolated: each runner has a network of its own, out to the internet through NAT only, and its localhost is its own (experimental)",
    },
    Key {
        name: "deny-networks",
        var: "RUNYARD_DENY_NETWORKS",
        default: "none",
        min: 0,
        max: 0,
        kind: Kind::Networks,
        about: "address ranges jobs may not reach besides the private ones and this host's subnets (the site's own network beyond its router), each with a reason: CIDR:reason,...",
    },
    Key {
        name: "expected-services",
        var: "RUNYARD_EXPECTED_SERVICES",
        default: "none",
        min: 0,
        max: 0,
        kind: Kind::Services,
        about: "services besides a stock Ubuntu Server's that doctor counts as expected, each with a reason: name:reason,... (none: only the stock ones)",
    },
    Key {
        name: "labels",
        var: "RUNYARD_LABELS",
        default: "runyard",
        min: 0,
        max: 0,
        kind: Kind::Labels,
        about: "labels of every runner, besides self-hosted, Linux, X64 and the repository's; CI_RUNS_ON names them (runyard sync registers runners added before again, each when idle)",
    },
    Key {
        name: "channel",
        var: "RUNYARD_CHANNEL",
        default: "release",
        min: 0,
        max: 0,
        kind: Kind::Channel,
        about: "which builds of runyard this host installs by itself, in the OS maintenance window, after the same checks as runyard update: release (the latest release), dev (the newest development build) or off. Never an older version than it runs",
    },
    Key {
        name: "stale-after-hours",
        var: "RUNYARD_STALE_AFTER_HOURS",
        default: "48",
        min: 12,
        max: 720,
        kind: Kind::Number,
        about: "a host whose channel has not looked for a newer runyard for this long (it looks once in each OS maintenance window; with windows on some days only, the days between them and one more), or that cannot take the newest release by itself, takes no job until it has, or until runyard sync brings it up to date (channel off: not checked)",
    },
    Key {
        name: "os-update",
        var: "RUNYARD_OS_UPDATE",
        default: "on",
        min: 0,
        max: 0,
        kind: Kind::OnOff,
        about: "OS maintenance: apt full-upgrade with the runners drained, reboot only if required",
    },
    Key {
        name: "maintenance-window",
        var: "RUNYARD_MAINTENANCE_WINDOW",
        default: crate::host::update::osupdate::DEFAULT_WINDOW,
        min: 0,
        max: 0,
        kind: Kind::Window,
        about: "the host's quiet window, for the OS maintenance and for its own update of runyard: HH:MM-HH:MM in UTC (it may pass midnight)",
    },
    Key {
        name: "maintenance-days",
        var: "RUNYARD_MAINTENANCE_DAYS",
        default: "daily",
        min: 0,
        max: 0,
        kind: Kind::Days,
        about: "days the window opens: daily, or a list like sat,sun (the day the window starts, UTC)",
    },
    Key {
        name: "maintenance-offset",
        var: "RUNYARD_MAINTENANCE_OFFSET",
        default: "auto",
        min: 0,
        max: 0,
        kind: Kind::Offset,
        about: "this host's start in the window, minutes (auto: a host named like node-alpha, node-beta, ... starts 0, 20, ... minutes in; another name gets a fixed value from the name)",
    },
];

/// Labels: comma-separated [A-Za-z0-9_.-], at least one.
fn labels_ok(v: &str) -> bool {
    !v.is_empty()
        && v.split(',').all(|l| {
            !l.is_empty()
                && l.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
        })
}

/// Settings that no longer exist: (name, variable, why). A file or declaration that still has one
/// is read without it; `doctor` warns, the update removes the line, `sync` says so.
pub const RETIRED: &[(&str, &str, &str)] = &[
    (
        "slot-wait-seconds",
        "RUNYARD_SLOT_WAIT_SECONDS",
        "retired in 0.19: a runner is online only while it holds a seat, so a job never waits for one",
    ),
    (
        "pause-when-full",
        "RUNYARD_PAUSE_WHEN_FULL",
        "retired in 0.19: seats are how the limit is kept, always (max-concurrent-jobs 0 for no limit)",
    ),
];

/// Settings that were renamed: (old name, old variable, new name, new variable, since). An update
/// moves the value to the new name by itself (bootstrap's migrate_conf).
pub const RENAMED: &[(&str, &str, &str, &str, &str)] = &[
    (
        "follow",
        "RUNYARD_FOLLOW",
        "channel",
        "RUNYARD_CHANNEL",
        "0.21",
    ),
    // The window is the host's for all its maintenance (its own update of runyard too), not
    // the OS update's alone; os-update (on or off) is still about the OS.
    (
        "os-update-window",
        "RUNYARD_OS_UPDATE_WINDOW",
        "maintenance-window",
        "RUNYARD_MAINTENANCE_WINDOW",
        "0.23",
    ),
    (
        "os-update-days",
        "RUNYARD_OS_UPDATE_DAYS",
        "maintenance-days",
        "RUNYARD_MAINTENANCE_DAYS",
        "0.23",
    ),
    (
        "os-update-offset",
        "RUNYARD_OS_UPDATE_OFFSET",
        "maintenance-offset",
        "RUNYARD_MAINTENANCE_OFFSET",
        "0.23",
    ),
];

/// The value of the setting `var` in `conf`: under its name, else under the name it had before
/// it was renamed (a file that the update has not rewritten yet).
pub fn value<'a>(conf: &'a crate::sys::Conf, var: &str) -> Option<&'a String> {
    conf.values.get(var).or_else(|| {
        RENAMED
            .iter()
            .filter(|(_, _, _, new, _)| *new == var)
            .find_map(|(_, old, ..)| conf.values.get(*old))
    })
}

/// The renamed setting of this old name or variable: (new name, new variable, since).
pub fn renamed(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    RENAMED
        .iter()
        .find(|(n, v, ..)| *n == name || *v == name)
        .map(|(_, _, n, v, since)| (*n, *v, *since))
}

/// The retired setting of this name or variable, with why.
pub fn retired(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    RETIRED
        .iter()
        .find(|(n, v, _)| *n == name || *v == name)
        .copied()
}

pub fn key(name: &str) -> Result<&'static Key, String> {
    if let Some((n, _, why)) = retired(name) {
        return Err(format!("{n} is {why}"));
    }
    if let Some((n, _, since)) = renamed(name) {
        return Err(format!("{name} was renamed to {n} in {since}"));
    }
    KEYS.iter()
        .find(|k| k.name == name || k.var == name)
        .ok_or_else(|| {
            format!(
                "unknown setting '{name}'; settings: {}",
                KEYS.iter().map(|k| k.name).collect::<Vec<_>>().join(", ")
            )
        })
}

/// The settings file without a line for `var`.
pub fn without(text: &str, var: &str) -> String {
    let prefix = format!("{var}=");
    let mut out: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with(&prefix))
        .map(|l| format!("{l}\n"))
        .collect();
    if !text.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

/// The value to write, checked (and normalized).
pub fn check(k: &Key, value: &str) -> Result<String, String> {
    use crate::host::update::osupdate;
    let v = value.trim();
    match k.kind {
        Kind::Number => {
            let n: u64 = v
                .parse()
                .map_err(|_| format!("{} must be a whole number, not '{value}'", k.name))?;
            if n < k.min || n > k.max {
                return Err(format!(
                    "{} must be between {} and {}, not {n}",
                    k.name, k.min, k.max
                ));
            }
            Ok(n.to_string())
        }
        Kind::OnOff => match v {
            "on" | "off" => Ok(v.to_string()),
            _ => Err(format!("{} must be on or off, not '{value}'", k.name)),
        },
        Kind::JobNetwork => match v {
            "shared" | "isolated" => Ok(v.to_string()),
            _ => Err(format!(
                "{} must be shared or isolated, not '{value}'",
                k.name
            )),
        },
        Kind::Channel => match v {
            "release" | "dev" | "off" => Ok(v.to_string()),
            _ => Err(format!(
                "{} must be release, dev or off, not '{value}'",
                k.name
            )),
        },
        Kind::Window => osupdate::parse_window(v)
            .map(|_| v.to_string())
            .ok_or_else(|| {
                format!(
                    "{} must be HH:MM-HH:MM in UTC, at least 30 minutes long, not '{value}'",
                    k.name
                )
            }),
        Kind::Days => osupdate::parse_days(v)
            .map(|_| v.to_ascii_lowercase())
            .ok_or_else(|| {
                format!(
                    "{} must be daily or a list like sat,sun, not '{value}'",
                    k.name
                )
            }),
        Kind::Labels => {
            if labels_ok(v) {
                Ok(v.to_string())
            } else {
                Err(format!(
                    "{} must be comma-separated labels of [A-Za-z0-9_.-], not '{value}'",
                    k.name
                ))
            }
        }
        Kind::Memory => crate::host::master::share::parse_memory(v)
            .map(|_| v.to_string())
            .ok_or_else(|| {
                format!(
                    "{} must be auto, off, or a size of at least 512M like 6G or 4096M, not '{value}'",
                    k.name
                )
            }),
        Kind::Services => crate::host::observe::inventory::parse_expected(v)
            .map(|a| {
                if a.is_empty() {
                    "none".to_string()
                } else {
                    a.iter()
                        .map(|x| format!("{}:{}", x.name, x.reason))
                        .collect::<Vec<_>>()
                        .join(",")
                }
            })
            .map_err(|e| format!("{}: {e}", k.name)),
        Kind::Networks => if k.name == "deny-networks" {
            crate::host::master::network::parse_deny(v)
        } else {
            crate::host::master::network::parse_allow(v)
        }
            .map(|a| {
                if a.is_empty() {
                    "none".to_string()
                } else {
                    a.iter()
                        .map(|x| format!("{}:{}", x.net, x.reason))
                        .collect::<Vec<_>>()
                        .join(",")
                }
            })
            .map_err(|e| format!("{}: {e}", k.name)),
        Kind::Offset => {
            if v == "auto" || v.parse::<u32>().is_ok_and(|m| m < 1440) {
                Ok(v.to_string())
            } else {
                Err(format!(
                    "{} must be auto or a number of minutes, not '{value}'",
                    k.name
                ))
            }
        }
    }
}

/// The value in effect: the file's, or the default the hooks use without it.
pub fn effective(conf: &sys::Conf, k: &Key) -> (String, &'static str) {
    match conf.values.get(k.var) {
        Some(v) => (v.clone(), "set"),
        None => (k.default.to_string(), "default"),
    }
}

/// The settings whose value is not runyard's default, as "name value (default d)".
pub fn changed(conf: &sys::Conf) -> Vec<String> {
    KEYS.iter()
        .filter_map(|k| {
            let (v, _) = effective(conf, k);
            (v != k.default).then(|| format!("{} {v} (default {})", k.name, k.default))
        })
        .collect()
}

/// Replace the line `VAR=...` (or add it) and keep every other line as it is.
pub fn edit(text: &str, var: &str, value: &str) -> String {
    let mut out = String::new();
    let mut done = false;
    for line in text.lines() {
        let t = line.trim_start();
        if !done
            && t.strip_prefix(var)
                .is_some_and(|r| r.trim_start().starts_with('='))
        {
            out.push_str(&format!("{var}={value}\n"));
            done = true;
        } else if done
            && t.strip_prefix(var)
                .is_some_and(|r| r.trim_start().starts_with('='))
        {
            // a second line for the same setting would win when the file is sourced: drop it
            continue;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        out.push_str(&format!("{var}={value}\n"));
    }
    out
}

/// Write `text` to `path` in one rename, with the owner and mode of the file it replaces.
pub fn write_atomic(path: &std::path::Path, text: &str) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let dir = path.parent().ok_or("no directory")?;
    let tmp = dir.join(format!(
        ".{}.new.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("conf"),
        std::process::id()
    ));
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        std::os::unix::fs::fchown(&f, Some(meta.uid()), Some(meta.gid()))?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", path.display()));
    }
    Ok(())
}

pub fn list(host: &Host) -> Result<i32, String> {
    let conf = host.conf()?;
    for k in KEYS {
        let (v, src) = effective(&conf, k);
        crate::host::say(&format!(
            "{:<20} {:<12} {:<10} {}",
            k.name,
            v,
            if src == "set" { "" } else { "(default)" },
            k.about
        ));
    }
    crate::host::say(&format!("{:<20} {}", "runner-root", conf.runner_root()));
    Ok(0)
}

pub fn get(host: &Host, name: &str) -> Result<i32, String> {
    let k = key(name)?;
    let (v, _) = effective(&host.conf()?, k);
    crate::out::data(&v);
    Ok(0)
}

pub fn set(host: &Host, name: &str, value: &str) -> Result<i32, String> {
    if !host.is_fake() && unsafe { libc::geteuid() } != 0 {
        return Err("config set must run as root (sudo runyard config set ...)".into());
    }
    let k = key(name)?;
    let n = check(k, value)?;
    let path = host.p(sys::CONF);
    let old_text =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let (old, _) = effective(&sys::Conf::parse(&old_text), k);
    if k.kind == Kind::Labels && old != n {
        crate::instance::note_host_labels(host, &old);
    }
    let new_text = edit(&old_text, k.var, &n);
    write_atomic(&path, &new_text)?;
    // read back what the hooks will read
    let (now, _) = effective(&host.conf()?, k);
    if now != n {
        return Err(format!(
            "wrote {}={n} to {}, but reading it back gives {now}",
            k.var,
            path.display()
        ));
    }
    crate::host::say(&format!(
        "runyard: {} {old} -> {n} ({}={n} in {})",
        k.name,
        k.var,
        sys::CONF
    ));
    if k.kind == Kind::Labels {
        crate::host::say(
            "runyard: applies to runners added from now on; runyard sync registers the others again with them, each when idle",
        );
    } else if k.kind == Kind::Networks {
        if host.is_fake() {
            return Ok(0);
        }
        // runyard-master would pick the lists up within 10 minutes; a change to what jobs may
        // reach is tried out now, and runners stay offline if it does not hold
        let p = crate::host::Paths::get();
        return Ok(
            match crate::host::master::network::check(&p, &mut crate::host::Stdout) {
                crate::host::master::network::State::Ok => {
                    crate::host::say(
                        "runyard: checked; runners online get the new lists when they next go online (systemctl restart applies them at once)",
                    );
                    0
                }
                crate::host::master::network::State::Fail(e) => {
                    crate::out::error(&format!("runyard: network: {e}"));
                    1
                }
                crate::host::master::network::State::Unknown => 1,
            },
        );
    } else if k.name == "max-concurrent-jobs" {
        crate::host::say(
            "runyard: applies at once without restarting anything: when the limit is raised, runners waiting offline come online; when it is lowered, idle runners go offline first and runners with a job keep it until the job ends",
        );
    } else if k.kind == Kind::Number || k.kind == Kind::OnOff {
        crate::host::say(
            "runyard: applies from the next job on; nothing is restarted and running jobs are not affected",
        );
    } else {
        crate::host::say(
            "runyard: applies at the next check of runyard-os-update.timer (every 15 minutes)",
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_replaces_adds_and_keeps_comments() {
        let t = "# c\nRUNYARD_ROOT=/srv\nRUNYARD_MAX_CONCURRENT_JOBS=2\n";
        assert_eq!(
            edit(t, "RUNYARD_MAX_CONCURRENT_JOBS", "3"),
            "# c\nRUNYARD_ROOT=/srv\nRUNYARD_MAX_CONCURRENT_JOBS=3\n"
        );
        assert_eq!(
            edit("A=1\n", "RUNYARD_MIN_FREE_GIB", "30"),
            "A=1\nRUNYARD_MIN_FREE_GIB=30\n"
        );
        // a later duplicate would win when sourced: it is removed
        assert_eq!(edit("X=1\nX=5\n", "X", "2"), "X=2\n");
        // a longer name with the same prefix is not touched
        assert_eq!(edit("XY=1\n", "X", "2"), "XY=1\nX=2\n");
    }

    #[test]
    fn a_renamed_setting_is_refused_by_its_old_name_with_the_new_one() {
        for (old, new) in [
            ("os-update-window", "maintenance-window"),
            ("os-update-days", "maintenance-days"),
            ("os-update-offset", "maintenance-offset"),
        ] {
            let e = key(old).err().unwrap_or_default();
            assert_eq!(e, format!("{old} was renamed to {new} in 0.23"));
            assert!(key(new).is_ok());
        }
        // os-update itself (on or off) keeps its name
        assert!(key("os-update").is_ok());
    }

    #[test]
    fn values_are_checked() {
        let k = key("max-concurrent-jobs").unwrap();
        assert_eq!(check(k, "3"), Ok("3".into()));
        let w = key("maintenance-window").unwrap();
        assert!(check(w, "18:00-21:00").is_ok() && check(w, "18:00").is_err());
        assert!(check(key("os-update").unwrap(), "maybe").is_err());
        assert_eq!(
            check(key("maintenance-days").unwrap(), "Sat,Sun"),
            Ok("sat,sun".into())
        );
        assert!(check(k, "17").is_err());
        assert!(check(k, "-1").is_err());
        assert!(check(k, "3; rm -rf /").is_err());
        assert!(key("runner-root").is_err());
        assert!(key("RUNYARD_MIN_FREE_GIB").is_ok());
    }
}
