//! What runs on this host, against what is expected (runyard_scheduler::inventory), and a record of
//! each look so that doctor also sees what changes over time.
//!
//! The record: /var/lib/runyard/inventory/<unix seconds>.json, written by runyard-wreck.timer
//! at most once an hour, kept 7 days.

use runyard_scheduler::inventory::{self, Class, Finding, Proc, Summary};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A service a host declares as expected, with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub name: String,
    pub reason: String,
}

/// `expected-services`: none, or name:reason,... (name as in systemd without `.service`; a
/// template's instances as `name@`).
pub fn parse_expected(v: &str) -> Result<Vec<Expected>, String> {
    let v = v.trim();
    if v.is_empty() || v == "none" {
        return Ok(vec![]);
    }
    v.split(',')
        .map(|item| {
            let (n, r) = item.trim().split_once(':').ok_or_else(|| {
                format!("'{item}' must be service:reason, for example docker:image-builds")
            })?;
            let (n, r) = (n.trim(), r.trim());
            let word = |s: &str, extra: &str| {
                s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c) || extra.contains(c))
            };
            if n.is_empty() || n.len() > 64 || !word(n, "@") || n.ends_with(".service") {
                return Err(format!(
                    "'{n}' is not a service name (as systemd names it, without .service)"
                ));
            }
            if r.len() < 3 || !word(r, "") {
                return Err(format!(
                    "the reason for {n} must be at least 3 characters of [A-Za-z0-9_.-], not '{r}'"
                ));
            }
            Ok(Expected {
                name: n.to_string(),
                reason: r.to_string(),
            })
        })
        .collect()
}

fn users() -> BTreeMap<u32, String> {
    fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split(':');
            let name = w.next()?;
            let uid = w.nth(1)?.parse().ok()?;
            Some((uid, name.to_string()))
        })
        .collect()
}

fn cgroup_of(pid: &str) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("0::").map(String::from))
}

/// A cgroup path as this system's systemd sees it. /proc shows paths from the root of the
/// cgroup namespace; when systemd runs below it (in a container that shares the host's
/// namespace), PID 1's cgroup is `<root>/init.scope`: paths are taken from `<root>`, and a
/// process outside it is not this system's.
pub fn relative(root: &str, cg: &str) -> Option<String> {
    if root.is_empty() {
        return Some(cg.to_string());
    }
    let rest = cg.strip_prefix(root)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| {
        if rest.is_empty() {
            "/".to_string()
        } else {
            rest.to_string()
        }
    })
}

/// Every process of this system as /proc shows it (those that end while it is read are left
/// out).
pub fn processes() -> Vec<Proc> {
    let names = users();
    let root = cgroup_of("1")
        .and_then(|c| c.strip_suffix("/init.scope").map(String::from))
        .unwrap_or_default();
    let mut out = vec![];
    let Ok(dir) = fs::read_dir("/proc") else {
        return out;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let base = e.path();
        let Ok(status) = fs::read_to_string(base.join("status")) else {
            continue;
        };
        let field = |k: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(k))
                .and_then(|v| v.split_whitespace().next())
                .map(String::from)
        };
        let (Some(ppid), Some(uid)) = (
            field("PPid:").and_then(|v| v.parse().ok()),
            field("Uid:").and_then(|v| v.parse::<u32>().ok()),
        ) else {
            continue;
        };
        let Some(cgroup) = cgroup_of(&pid.to_string()).and_then(|c| relative(&root, &c)) else {
            continue;
        };
        let comm = fs::read_to_string(base.join("comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        out.push(Proc {
            pid,
            ppid,
            user: names.get(&uid).cloned().unwrap_or_else(|| uid.to_string()),
            cgroup,
            comm,
        });
    }
    out
}

fn sudo_rules() -> Vec<Finding> {
    let mut files = vec![PathBuf::from("/etc/sudoers")];
    if let Ok(d) = fs::read_dir("/etc/sudoers.d") {
        let mut more: Vec<PathBuf> = d.flatten().map(|e| e.path()).collect();
        more.sort();
        files.extend(more);
    }
    let mut out = vec![];
    for f in files {
        match fs::read_to_string(&f) {
            Ok(t) => out.extend(inventory::sudoers(&f.display().to_string(), &t)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => out.push(Finding {
                class: Class::Unknown,
                key: format!("unreadable {}", f.display()),
                why: format!(
                    "could not read {} (run doctor with sudo to check the sudo rules)",
                    f.display()
                ),
            }),
        }
    }
    out
}

fn temp_entries() -> Vec<(String, String)> {
    let names = users();
    ["/tmp", "/var/tmp"]
        .iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flat_map(|d| d.flatten())
        .filter_map(|e| {
            let m = e.path().symlink_metadata().ok()?;
            let owner = names
                .get(&m.uid())
                .cloned()
                .unwrap_or_else(|| m.uid().to_string());
            Some((e.path().display().to_string(), owner))
        })
        .collect()
}

/// Lines per unit in the journal of the last hour.
fn journal_lines() -> BTreeMap<String, u64> {
    let o = crate::sys::capture(
        "journalctl",
        &[
            "-q",
            "--since=-1h",
            "-o",
            "json",
            "--output-fields=_SYSTEMD_UNIT",
        ],
    );
    let mut n: BTreeMap<String, u64> = BTreeMap::new();
    for l in o.stdout.lines() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(l)
            && let Some(u) = v.get("_SYSTEMD_UNIT").and_then(|u| u.as_str())
        {
            *n.entry(u.to_string()).or_default() += 1;
        }
    }
    n
}

/// "Archived and active journals take up 409.5M in the file system."
pub fn parse_disk_usage(s: &str) -> Option<u64> {
    let w = s.split_whitespace().skip_while(|w| *w != "up").nth(1)?;
    let (num, unit) = w.split_at(w.find(|c: char| c.is_ascii_alphabetic())?);
    let x: f64 = num.parse().ok()?;
    let m = match unit {
        "B" => 1.0,
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((x * m) as u64)
}

/// Updates apt has: (all, security), from update-notifier's apt-check ("N;M" on stderr).
pub fn apt_updates() -> Option<(u64, u64)> {
    let o = crate::sys::capture("/usr/lib/update-notifier/apt-check", &[]);
    let (a, s) = o.stderr.trim().split_once(';')?;
    Some((a.trim().parse().ok()?, s.trim().parse().ok()?))
}

/// The memory cgroups removed but not freed yet, from the root's cgroup.stat.
fn dying_memory_cgroups() -> Option<u64> {
    parse_dying(&fs::read_to_string("/sys/fs/cgroup/cgroup.stat").ok()?)
}

/// `nr_dying_subsys_memory` of a cgroup.stat (kernels from 6.11), else `nr_dying_descendants`.
pub fn parse_dying(stat: &str) -> Option<u64> {
    let field = |k: &str| {
        stat.lines()
            .find_map(|l| l.strip_prefix(k)?.trim().parse::<u64>().ok())
    };
    field("nr_dying_subsys_memory ").or_else(|| field("nr_dying_descendants "))
}

fn meminfo(key: &str) -> Option<u64> {
    fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
        .map(|k| k * 1024)
}

/// One look: what is not expected, and the summary to keep.
pub fn look(conf: &crate::sys::Conf, now: i64) -> (Vec<Finding>, Summary) {
    let extra: BTreeSet<String> = conf
        .values
        .get("RUNYARD_EXPECTED_SERVICES")
        .and_then(|v| parse_expected(v).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.name)
        .collect();
    let procs = processes();
    let jobs = procs.iter().filter(|p| p.comm == "Runner.Worker").count() as u32;
    let mut found = inventory::processes(&procs, &extra);
    found.extend(sudo_rules());
    // what runyard left on the host, against its records (footprint.rs)
    found.extend(super::footprint::look(&crate::sys::Host::new(None), conf));
    let tmp = temp_entries();
    found.extend(inventory::temp_files(&tmp));
    found.extend(inventory::journal(&journal_lines()));
    let journal = parse_disk_usage(&crate::sys::capture("journalctl", &["--disk-usage"]).stdout);
    if let (Some(used), Some((_, size))) = (
        journal,
        crate::sys::disk_space(Path::new("/var/log/journal")),
    ) && let Some(f) = inventory::journal_size(used, size)
    {
        found.push(f);
    }
    found.sort();
    let mut amounts = BTreeMap::new();
    amounts.insert(inventory::TEMP_ENTRIES.to_string(), tmp.len() as u64);
    if let Some(j) = journal {
        amounts.insert("journal bytes".to_string(), j);
    }
    if let Some(d) = dying_memory_cgroups() {
        amounts.insert(inventory::DYING_CGROUPS.to_string(), d);
    }
    if let Some(b) = meminfo("SUnreclaim:") {
        amounts.insert(inventory::UNRECLAIMABLE.to_string(), b);
    }
    if let Some(b) = meminfo("Percpu:") {
        amounts.insert(inventory::PERCPU.to_string(), b);
    }
    if let (Some(t), Some(f)) = (meminfo("SwapTotal:"), meminfo("SwapFree:")) {
        amounts.insert("swap used bytes".to_string(), t.saturating_sub(f));
    }
    if let Some(used) = crate::sys::disk_used(Path::new(&conf.runner_root())) {
        amounts.insert(
            format!(
                "{} {}",
                runyard_scheduler::inventory::FS_BYTES,
                conf.runner_root()
            ),
            used,
        );
    }
    if let Some((_, security)) = apt_updates() {
        amounts.insert("security updates pending".to_string(), security);
    }
    let summary = Summary {
        at: now,
        jobs,
        findings: found.iter().map(|f| f.key.clone()).collect(),
        amounts,
    };
    (found, summary)
}

pub fn dir(var_lib: &Path) -> PathBuf {
    var_lib.join("inventory")
}

/// Kept this long.
const KEEP: i64 = 7 * 86400;

/// The kept summaries, oldest first.
pub fn records(d: &Path) -> Vec<Summary> {
    let mut v: Vec<Summary> = fs::read_dir(d)
        .map(|r| {
            r.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
                .filter_map(|e| serde_json::from_str(&fs::read_to_string(e.path()).ok()?).ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|s: &Summary| s.at);
    v
}

/// For runyard-wreck.timer: a look an hour, kept for 7 days.
pub fn record_hourly(p: &crate::host::Paths, out: &mut dyn crate::host::Out) {
    let d = dir(&p.var_lib);
    let now = crate::host::master::demand::now_epoch();
    if records(&d)
        .last()
        .is_some_and(|s| now - s.at < 3600 && s.at <= now)
    {
        return;
    }
    let conf = crate::sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let (found, summary) = look(&conf, now);
    let _ = crate::host::mkdir_mode(&d, 0o755);
    if let Ok(j) = serde_json::to_string(&summary) {
        let _ = crate::host::write_atomic(&d.join(format!("{now}.json")), j.as_bytes(), 0o644);
    }
    if let Ok(r) = fs::read_dir(&d) {
        for e in r.flatten() {
            let old = e
                .file_name()
                .to_string_lossy()
                .strip_suffix(".json")
                .and_then(|t| t.parse::<i64>().ok())
                .is_none_or(|t| now - t > KEEP);
            if old {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    let bad = found
        .iter()
        .filter(|f| f.class == Class::Unexpected)
        .count();
    if bad > 0 {
        out.line(&format!(
            "{bad} thing(s) on this host cross a boundary runyard keeps; run runyard doctor"
        ));
    }
}

/// For doctor: (level is fail, level is warn, lines).
pub fn report(conf: &crate::sys::Conf, var_lib: &Path, now: i64) -> (bool, bool, Vec<String>) {
    let (found, summary) = look(conf, now);
    let mut rec = records(&dir(var_lib));
    rec.push(summary);
    let mut lines: Vec<String> = found.iter().map(|f| f.why.clone()).collect();
    let mut trend = inventory::trend(&rec);
    trend.extend(inventory::daily(&rec));
    let fail = found.iter().any(|f| f.class == Class::Unexpected);
    let warn = !found.is_empty() || !trend.is_empty();
    lines.extend(trend);
    (fail, warn, lines)
}

/// For doctor: whether security updates have been pending at every look of the last 7 days
/// (the kept records), and since when.
pub fn security_pending_for_a_week(var_lib: &Path, now: i64) -> bool {
    let rec = records(&dir(var_lib));
    let week: Vec<&Summary> = rec.iter().filter(|s| now - s.at <= KEEP).collect();
    week.first().is_some_and(|s| now - s.at >= KEEP - 3600)
        && week.iter().all(|s| {
            s.amounts
                .get("security updates pending")
                .is_some_and(|n| *n > 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_services_need_a_reason() {
        let e = parse_expected("docker:image-builds, cups@:lab-printer").unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[1].name, "cups@");
        assert_eq!(parse_expected("none"), Ok(vec![]));
        assert!(parse_expected("docker").is_err());
        assert!(parse_expected("docker:x").is_err());
        assert!(parse_expected("docker.service:builds").is_err());
        assert!(parse_expected("a b:builds").is_err());
    }

    #[test]
    fn dying_memory_cgroups_from_cgroup_stat() {
        let new = "nr_descendants 89\nnr_dying_descendants 2685\nnr_dying_subsys_cpu 0\nnr_dying_subsys_memory 2600\n";
        assert_eq!(parse_dying(new), Some(2600));
        assert_eq!(
            parse_dying("nr_descendants 3\nnr_dying_descendants 7\n"),
            Some(7)
        );
        assert_eq!(parse_dying(""), None);
    }

    #[test]
    fn journal_disk_usage() {
        assert_eq!(
            parse_disk_usage("Archived and active journals take up 409.5M in the file system."),
            Some((409.5 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(parse_disk_usage("take up 2.0G in"), Some(2 << 30));
        assert_eq!(parse_disk_usage("nothing"), None);
    }

    #[test]
    fn cgroups_relative_to_this_systems_root() {
        assert_eq!(
            relative("", "/system.slice/ssh.service").as_deref(),
            Some("/system.slice/ssh.service")
        );
        assert_eq!(
            relative("/docker/abc", "/docker/abc/system.slice/ssh.service").as_deref(),
            Some("/system.slice/ssh.service")
        );
        assert_eq!(relative("/docker/abc", "/docker/abcd/x.service"), None);
        assert_eq!(relative("/docker/abc", "/docker/other"), None);
        assert_eq!(relative("/docker/abc", "/docker/abc").as_deref(), Some("/"));
    }
}
