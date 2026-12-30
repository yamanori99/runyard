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
    /// auto, or a whole number between min and max.
    NumberOrAuto,
    /// auto, or a size like 6G or 512M between min and max (both in MiB).
    Size,
    OnOff,
    /// HH:MM-HH:MM (UTC).
    Window,
    /// daily, or days like sat,sun.
    Days,
    /// auto, or minutes.
    Offset,
    /// auto, or k/N (host/master/demand.rs, Share).
    Share,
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
        default: "auto",
        min: 0,
        max: 16,
        kind: Kind::NumberOrAuto,
        about: "jobs that may run at the same time on this host, over all runners: auto (one for each 4 GiB of the jobs' memory, as many as the host has CPUs at most, 1 to 16), or a number (0 = no limit)",
    },
    Key {
        name: "min-free-gib",
        var: "RUNYARD_MIN_FREE_GIB",
        default: "auto",
        min: 1,
        max: 10000,
        kind: Kind::NumberOrAuto,
        about: "free disk space (GiB) a job needs to start: auto (a tenth of the file system of the runners, 10 to 50), or a number",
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
        name: "memory-reserve",
        var: "RUNYARD_MEMORY_RESERVE",
        default: "auto",
        min: 1024,
        max: 1 << 20,
        kind: Kind::Size,
        about: "memory the host keeps for the OS, the runners' listeners and runyard; the rest is the jobs': auto (an eighth of the host's memory, 1G to 4G), or a size of at least 1G like 6G",
    },
    Key {
        name: "swap-per-job",
        var: "RUNYARD_SWAP_PER_JOB",
        default: "auto",
        min: 0,
        max: 1 << 20,
        kind: Kind::Size,
        about: "swap a job may use: auto (a quarter of its memory), or a size like 2G (0M: none)",
    },
    Key {
        name: "tasks-per-job",
        var: "RUNYARD_TASKS_PER_JOB",
        default: "4096",
        min: 512,
        max: 65536,
        kind: Kind::Number,
        about: "processes and threads a runner and its job may have together",
    },
    Key {
        name: "job-size-runs",
        var: "RUNYARD_JOB_SIZE_RUNS",
        default: "5",
        min: 1,
        max: 50,
        kind: Kind::Number,
        about: "how many of a job's last runs its memory is expected from (the most it used in them)",
    },
    Key {
        name: "job-size-margin",
        var: "RUNYARD_JOB_SIZE_MARGIN",
        default: "15",
        min: 0,
        max: 100,
        kind: Kind::Number,
        about: "percent added to what a job used while it has fewer runs than job-size-runs",
    },
    Key {
        name: "job-size-prior",
        var: "RUNYARD_JOB_SIZE_PRIOR",
        default: "50",
        min: 10,
        max: 100,
        kind: Kind::Number,
        about: "percent of the jobs' memory a job is expected to need when nothing is known of it or of its repository",
    },
    Key {
        name: "memory-stop-pressure",
        var: "RUNYARD_MEMORY_STOP_PRESSURE",
        default: "10",
        min: 5,
        max: 50,
        kind: Kind::Number,
        about: "percent of the time a job's tasks all wait for memory (over 10 s) from which the job counts as waiting for memory",
    },
    Key {
        name: "memory-stop-after-seconds",
        var: "RUNYARD_MEMORY_STOP_AFTER_SECONDS",
        default: "30",
        min: 10,
        max: 600,
        kind: Kind::Number,
        about: "how long a job within its memory must wait for memory, with the jobs' memory used up, before the job furthest beyond its own is stopped",
    },
    Key {
        name: "cpu-gate-close-percent",
        var: "RUNYARD_CPU_GATE_CLOSE_PERCENT",
        default: "40",
        min: 10,
        max: 100,
        kind: Kind::Number,
        about: "percent of the time the jobs wait for CPU (over a minute) from which no further job starts, once it lasts cpu-gate-close-seconds",
    },
    Key {
        name: "cpu-gate-close-seconds",
        var: "RUNYARD_CPU_GATE_CLOSE_SECONDS",
        default: "120",
        min: 30,
        max: 900,
        kind: Kind::Number,
        about: "how long the jobs must wait that much for CPU before no further job starts",
    },
    Key {
        name: "cpu-gate-open-percent",
        var: "RUNYARD_CPU_GATE_OPEN_PERCENT",
        default: "20",
        min: 0,
        max: 99,
        kind: Kind::Number,
        about: "percent of the time the jobs wait for CPU below which jobs start again, once it lasts cpu-gate-open-seconds (at or above cpu-gate-close-percent: as soon as the waiting is below that)",
    },
    Key {
        name: "cpu-gate-open-seconds",
        var: "RUNYARD_CPU_GATE_OPEN_SECONDS",
        default: "60",
        min: 10,
        max: 900,
        kind: Kind::Number,
        about: "how long the jobs must wait that little for CPU before jobs start again",
    },
    Key {
        name: "cpu-gate-min-jobs",
        var: "RUNYARD_CPU_GATE_MIN_JOBS",
        default: "2",
        min: 1,
        max: 17,
        kind: Kind::Number,
        about: "the running jobs from which waiting for CPU holds a further job back (17: never, as at most 16 run)",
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
        default: "isolated",
        min: 0,
        max: 0,
        kind: Kind::JobNetwork,
        about: "isolated: each runner has a network of its own, out to the internet through NAT only, and its localhost is its own; shared: jobs use the host's network stack (localhost is the host's), within the access lists",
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
    Key {
        name: "github-share",
        var: "RUNYARD_GITHUB_SHARE",
        default: "auto",
        min: 0,
        max: 0,
        kind: Kind::Share,
        about: "this host's place among the hosts that share GitHub's request limit, k/N: it plans with an Nth of what is left (a quarter at most) and looks at its own times (sync writes it; auto: a quarter, at no fixed times)",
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
        Kind::NumberOrAuto => {
            if v == "auto" {
                return Ok(v.to_string());
            }
            let n: u64 = v.parse().map_err(|_| {
                format!("{} must be auto or a whole number, not '{value}'", k.name)
            })?;
            // 0 is "no limit" where the range starts at 0; elsewhere the floor holds
            if n < k.min || n > k.max {
                return Err(format!(
                    "{} must be auto or between {} and {}, not {n}",
                    k.name, k.min, k.max
                ));
            }
            Ok(n.to_string())
        }
        Kind::Size => {
            if v == "auto" {
                return Ok(v.to_string());
            }
            let mib = parse_size(v).map(|b| b >> 20).ok_or_else(|| {
                format!(
                    "{} must be auto or a size like 6G or 512M, not '{value}'",
                    k.name
                )
            })?;
            if mib < k.min || mib > k.max {
                return Err(format!(
                    "{} must be auto or between {} and {}, not {v}",
                    k.name,
                    size_text(k.min),
                    size_text(k.max)
                ));
            }
            Ok(v.to_string())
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
        Kind::Share => {
            if v == "auto" || crate::host::master::demand::Share::parse(v).is_some() {
                Ok(v.to_string())
            } else {
                Err(format!(
                    "{} must be auto or k/N, with k from 1 to N and N up to {}, not '{value}'",
                    k.name,
                    crate::host::master::demand::MOST_HOSTS
                ))
            }
        }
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

/// A size like `6G` or `512M`, in bytes.
pub fn parse_size(v: &str) -> Option<u64> {
    let (n, unit) = v.split_at(v.len().checked_sub(1)?);
    let n: u64 = n.parse().ok()?;
    match unit {
        "G" => n.checked_mul(1 << 30),
        "M" => n.checked_mul(1 << 20),
        _ => None,
    }
}

/// MiB as a size the settings take: `1G`, `512M`.
fn size_text(mib: u64) -> String {
    if mib >= 1024 && mib.is_multiple_of(1024) {
        format!("{}G", mib / 1024)
    } else {
        format!("{mib}M")
    }
}

/// The value of a number setting in a host's file; its default when it is not set or does not
/// read (`doctor` reports a value that does not read), and never outside its range.
fn number(conf: &sys::Conf, name: &str) -> u64 {
    let Some(k) = KEYS.iter().find(|k| k.name == name) else {
        return 0;
    };
    let default = k.default.parse().unwrap_or(k.min);
    conf.values
        .get(k.var)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| (k.min..=k.max).contains(n))
        .unwrap_or(default)
}

/// The value of a size setting in a host's file, in bytes; None: auto (also when it does not
/// read or is outside its range).
fn size(conf: &sys::Conf, name: &str) -> Option<u64> {
    let k = KEYS.iter().find(|k| k.name == name)?;
    let b = parse_size(conf.values.get(k.var)?.trim())?;
    (k.min..=k.max).contains(&(b >> 20)).then_some(b)
}

/// What the host's decisions depend on, from its settings (runyard_scheduler::tuning).
pub fn tuning(conf: &sys::Conf) -> runyard_scheduler::tuning::Tuning {
    use runyard_scheduler::{cpu, tuning::Tuning};
    Tuning {
        reserve: size(conf, "memory-reserve"),
        swap_per_job: size(conf, "swap-per-job"),
        tasks_per_job: number(conf, "tasks-per-job"),
        job_size_margin: number(conf, "job-size-margin"),
        job_size_runs: number(conf, "job-size-runs") as usize,
        job_size_prior: number(conf, "job-size-prior"),
        memory_stop_pressure: number(conf, "memory-stop-pressure") as f64,
        memory_stop_after: number(conf, "memory-stop-after-seconds") as f64,
        cpu: cpu::Limits {
            close_pct: number(conf, "cpu-gate-close-percent") as f64,
            close_secs: number(conf, "cpu-gate-close-seconds") as f64,
            open_pct: number(conf, "cpu-gate-open-percent") as f64,
            open_secs: number(conf, "cpu-gate-open-seconds") as f64,
            min_jobs: number(conf, "cpu-gate-min-jobs") as usize,
        },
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
        // what auto comes to on this host, so that the value in force can be read here
        let v = match derived(host, &conf, k) {
            Some(d) if v == "auto" => format!("auto ({d})"),
            _ => v,
        };
        crate::host::say(&format!(
            "{:<26} {:<12} {:<10} {}",
            k.name,
            v,
            if src == "set" { "" } else { "(default)" },
            k.about
        ));
    }
    crate::host::say(&format!("{:<26} {}", "runner-root", conf.runner_root()));
    Ok(0)
}

/// What a setting left at auto comes to on this host (None: not such a setting, or what it is
/// worked out from cannot be read).
pub fn derived(host: &Host, conf: &sys::Conf, k: &Key) -> Option<String> {
    use runyard_scheduler::memory;
    let total = || {
        fs::read_to_string(host.p("/proc/meminfo"))
            .ok()
            .and_then(|t| sys::parse_meminfo(&t))
            .map(|(_, total)| total)
            .filter(|t| *t > 0)
    };
    let t = tuning(conf);
    let gib = |b: u64| format!("{:.1}G", b as f64 / memory::GIB as f64);
    match k.name {
        "max-concurrent-jobs" => crate::seat_limit::limit_on(host, conf)
            .ok()
            .map(|n| n.to_string()),
        "min-free-gib" => sys::disk_space(&host.p(conf.runner_root()))
            .map(|(_, total)| conf.min_free_gib(Some(total)).to_string()),
        "memory-reserve" => total().map(|m| gib(memory::reserve_of(m, &t))),
        "swap-per-job" => {
            let seats = crate::seat_limit::limit_on(host, conf)
                .ok()
                .filter(|n| *n > 0);
            let mem = crate::host::master::share::setting(conf);
            memory::compute(mem, total()?, seats, &t).swap.map(gib)
        }
        _ => None,
    }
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
    } else if k.kind == Kind::Size || k.name == "tasks-per-job" {
        crate::host::say(
            "runyard: applies without restarting anything: to a job when its runner next goes online, to the host's own limit within 5 minutes; running jobs keep what they have",
        );
    } else if k.kind == Kind::Number || k.kind == Kind::NumberOrAuto || k.kind == Kind::OnOff {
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
    fn sizes_and_automatic_values_are_checked_against_their_floors() {
        let r = key("memory-reserve").unwrap();
        assert_eq!(check(r, "auto"), Ok("auto".into()));
        assert_eq!(check(r, "6G"), Ok("6G".into()));
        assert_eq!(check(r, "1024M"), Ok("1024M".into()));
        // the floor: runyard's own room and the OS's
        assert_eq!(
            check(r, "512M").unwrap_err(),
            "memory-reserve must be auto or between 1G and 1024G, not 512M"
        );
        for bad in [
            "",
            "6",
            "6g",
            "1.5G",
            "-1G",
            "lots",
            "99999999999999999999G",
        ] {
            assert!(check(r, bad).is_err(), "{bad}");
        }
        let s = key("swap-per-job").unwrap();
        assert_eq!(check(s, "0M"), Ok("0M".into()));
        assert_eq!(check(s, "2G"), Ok("2G".into()));
        let j = key("max-concurrent-jobs").unwrap();
        assert_eq!(check(j, "auto"), Ok("auto".into()));
        assert_eq!(check(j, "0"), Ok("0".into()));
        assert_eq!(
            check(j, "17").unwrap_err(),
            "max-concurrent-jobs must be auto or between 0 and 16, not 17"
        );
        let d = key("min-free-gib").unwrap();
        assert_eq!(check(d, "auto"), Ok("auto".into()));
        assert!(check(d, "0").is_err());
        // every number setting refuses a value outside its range, at both ends
        for k in KEYS.iter().filter(|k| k.kind == Kind::Number) {
            assert!(check(k, &k.min.to_string()).is_ok(), "{}", k.name);
            assert!(check(k, &k.max.to_string()).is_ok(), "{}", k.name);
            assert!(check(k, &(k.max + 1).to_string()).is_err(), "{}", k.name);
            if k.min > 0 {
                assert!(check(k, &(k.min - 1).to_string()).is_err(), "{}", k.name);
            }
            // and its default is a value it takes
            assert_eq!(check(k, k.default), Ok(k.default.to_string()), "{}", k.name);
        }
    }

    #[test]
    fn a_hosts_file_gives_the_values_its_decisions_use() {
        use runyard_scheduler::tuning::Tuning;
        // nothing set: what runyard's decisions used before these were settings
        assert_eq!(tuning(&sys::Conf::parse("")), Tuning::default());
        let t = tuning(&sys::Conf::parse(
            "RUNYARD_MEMORY_RESERVE=6G\nRUNYARD_SWAP_PER_JOB=0M\nRUNYARD_TASKS_PER_JOB=8192\n\
             RUNYARD_JOB_SIZE_RUNS=10\nRUNYARD_JOB_SIZE_MARGIN=30\nRUNYARD_JOB_SIZE_PRIOR=25\n\
             RUNYARD_MEMORY_STOP_PRESSURE=20\nRUNYARD_MEMORY_STOP_AFTER_SECONDS=120\n\
             RUNYARD_CPU_GATE_CLOSE_PERCENT=60\nRUNYARD_CPU_GATE_CLOSE_SECONDS=300\n\
             RUNYARD_CPU_GATE_OPEN_PERCENT=30\nRUNYARD_CPU_GATE_OPEN_SECONDS=90\n\
             RUNYARD_CPU_GATE_MIN_JOBS=3\n",
        ));
        assert_eq!(
            t,
            Tuning {
                reserve: Some(6 << 30),
                swap_per_job: Some(0),
                tasks_per_job: 8192,
                job_size_margin: 30,
                job_size_runs: 10,
                job_size_prior: 25,
                memory_stop_pressure: 20.0,
                memory_stop_after: 120.0,
                cpu: runyard_scheduler::cpu::Limits {
                    close_pct: 60.0,
                    close_secs: 300.0,
                    open_pct: 30.0,
                    open_secs: 90.0,
                    min_jobs: 3,
                },
            }
        );
        // a file changed by hand to values outside the ranges: none of them is used (doctor
        // names the lines); the host decides as if they were not set
        let bad = tuning(&sys::Conf::parse(
            "RUNYARD_MEMORY_RESERVE=1M\nRUNYARD_TASKS_PER_JOB=1\nRUNYARD_JOB_SIZE_RUNS=0\n\
             RUNYARD_MEMORY_STOP_AFTER_SECONDS=0\nRUNYARD_CPU_GATE_CLOSE_SECONDS=x\n\
             RUNYARD_SWAP_PER_JOB=auto\n",
        ));
        assert_eq!(bad, Tuning::default());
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
