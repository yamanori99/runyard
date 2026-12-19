//! What runs on a host, sorted against what is expected there.
//!
//! `doctor` does not only look for the failures it knows: it assumes leaks nobody thought of. So
//! everything it sees is classified against a list of what is expected (an allowlist), and what
//! the list does not name is reported as unknown, never passed over in silence. Some things are
//! more than unknown: they cross a boundary runyard keeps (a runner user's process outside the
//! runners' units, a sudo rule for a runner user), and fail.
//!
//! Over time ([`trend`]): a summary of each look is kept, and what appeared since the previous
//! one, or grew hour after hour while no job ran, is reported too.

use std::collections::{BTreeMap, BTreeSet};

/// A process as `/proc` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    /// The user name (or the uid when it has none).
    pub user: String,
    /// Its cgroup (v2), e.g. `/system.slice/ssh.service`.
    pub cgroup: String,
    /// Its name (`comm`).
    pub comm: String,
}

/// How a finding is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// On the list (nothing is reported).
    Expected,
    /// Not on the list: doctor warns and names it.
    Unknown,
    /// Against a rule runyard keeps: doctor fails.
    Unexpected,
}

/// One thing doctor reports, with why. `key` names it the same way from one look to the next.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub class: Class,
    pub key: String,
    pub why: String,
}

/// The services of a stock Ubuntu Server (26.04), by unit name without `.service` (a template's
/// instance by its prefix, `getty@`). Anything else in system.slice is unknown until a host
/// declares it (`expected-services`, each with a reason).
pub const UBUNTU_SERVICES: &[&str] = &[
    "accounts-daemon",
    "apport",
    "atd",
    "avahi-daemon",
    "chrony",
    "chronyd",
    "cron",
    "dbus",
    "fwupd",
    "getty@",
    "irqbalance",
    "iscsid",
    "lvm2-lvmpolld",
    "ModemManager",
    "multipathd",
    "networkd-dispatcher",
    "packagekit",
    "polkit",
    "power-profiles-daemon",
    "rsyslog",
    "serial-getty@",
    "snapd",
    "ssh",
    "sshd",
    "thermald",
    "udisks2",
    "unattended-upgrades",
    "upower",
    "wpa_supplicant",
];

/// Services of a stock Ubuntu Server that a runner host does not need, with what they are for:
/// each is a root process that only adds to what can go wrong. runyard never stops one; doctor
/// names those that run, unless the host declares them (`expected-services`). snapd only when no
/// snap but its own is installed.
pub const UNNEEDED_SERVICES: &[(&str, &str)] = &[
    ("ModemManager", "mobile broadband modems"),
    ("multipathd", "multipath storage (SAN)"),
    ("udisks2", "disks mounted by a desktop user"),
    ("upower", "batteries and power supplies of a desktop"),
    ("snapd", "snap packages, and none is installed"),
];

/// The unneeded services among `active` (unit names without `.service`) that the host did not
/// declare. `snaps`: names of the installed snaps.
pub fn unneeded(
    active: &BTreeSet<String>,
    snaps: &[String],
    declared: &BTreeSet<String>,
) -> Vec<(&'static str, &'static str)> {
    let own = |n: &str| n == "snapd" || n == "bare" || n.starts_with("core");
    UNNEEDED_SERVICES
        .iter()
        .filter(|(n, _)| active.contains(*n) && !declared.contains(*n))
        .filter(|(n, _)| *n != "snapd" || snaps.iter().all(|s| own(s)))
        .map(|(n, w)| (*n, *w))
        .collect()
}

/// A runner user: `ry-...` (0.10 and later) or `gha-...` (before).
pub fn runner_user(u: &str) -> bool {
    u.starts_with("ry-") || u.starts_with("gha-")
}

/// The unit a cgroup path ends in (`ssh.service`), if any.
fn leaf_unit(cg: &str) -> Option<&str> {
    cg.rsplit('/')
        .find(|p| p.ends_with(".service") || p.ends_with(".scope"))
}

fn runner_unit(u: &str) -> bool {
    u.starts_with("runyard-runner@") || u.starts_with("actions.runner.")
}

/// The service a unit name stands for in the list: `ssh.service` -> `ssh`, `getty@tty1.service`
/// -> `getty@`.
fn service_name(unit: &str) -> &str {
    let base = unit.strip_suffix(".service").unwrap_or(unit);
    match base.find('@') {
        Some(i) => base.get(..=i).unwrap_or(base),
        None => base,
    }
}

/// Classify one process. `extra`: services the host declares (name as in [`UBUNTU_SERVICES`]).
pub fn process(p: &Proc, extra: &BTreeSet<String>) -> Finding {
    let ok = |key: String| Finding {
        class: Class::Expected,
        key,
        why: String::new(),
    };
    let cg = p.cgroup.as_str();
    let unit = leaf_unit(cg).unwrap_or("");
    // kernel threads, PID 1
    if p.pid == 2 || p.ppid == 2 || cg == "/init.scope" {
        return ok("kernel and PID 1".into());
    }
    if runner_user(&p.user) {
        if cg.starts_with("/runyard.slice/") && runner_unit(unit) {
            return ok(format!("runner {unit}"));
        }
        return Finding {
            class: Class::Unexpected,
            key: format!("process of {} in {cg}", p.user),
            why: format!(
                "a process of runner user {} ({}, pid {}) runs outside the runners' units, where none of their limits apply",
                p.user, p.comm, p.pid
            ),
        };
    }
    if cg.starts_with("/runyard.slice/") {
        if runner_unit(unit) {
            // the seat check (runyard) and the hooks (runyard-clerk) run as root in the runner's unit
            if matches!(p.comm.as_str(), "runyard" | "runyard-clerk") {
                return ok(format!("runyard in {unit}"));
            }
            return Finding {
                class: Class::Unknown,
                key: format!("{} in {unit}", p.comm),
                why: format!(
                    "{} (pid {}, user {}) runs in {unit}, but not as the runner's user",
                    p.comm, p.pid, p.user
                ),
            };
        }
        if unit.starts_with("runyard-") && cg.starts_with("/runyard.slice/runyard-system.slice/") {
            return ok(format!("runyard's {unit}"));
        }
        return Finding {
            class: Class::Unknown,
            key: cg.to_string(),
            why: format!(
                "{} (pid {}) runs in {cg}, which is not runyard's",
                p.comm, p.pid
            ),
        };
    }
    if cg.starts_with("/user.slice/") {
        return ok("administrators' sessions".into());
    }
    if let Some(rest) = cg.strip_prefix("/system.slice/") {
        let name = service_name(unit);
        if unit.starts_with("systemd-") || UBUNTU_SERVICES.contains(&name) || extra.contains(name) {
            return ok(format!("service {name}"));
        }
        // netplan writes netplan-wpa-<interface>.service for a Wi-Fi interface it configures
        if unit.starts_with("netplan-wpa-") && p.comm == "wpa_supplicant" {
            return ok("netplan's Wi-Fi supplicant".into());
        }
        let what = if unit.is_empty() { rest } else { unit };
        return Finding {
            class: Class::Unknown,
            key: format!("service {what}"),
            why: format!(
                "{what} ({}) is not a service of a stock Ubuntu Server; if it belongs here, declare it: runyard config set expected-services {}:<reason>",
                p.comm, name
            ),
        };
    }
    Finding {
        class: Class::Unknown,
        key: cg.to_string(),
        why: format!("{} (pid {}, user {}) runs in {cg}", p.comm, p.pid, p.user),
    }
}

/// Every process, one finding per key (the first process of each speaks for the rest), the
/// expected ones left out.
pub fn processes(ps: &[Proc], extra: &BTreeSet<String>) -> Vec<Finding> {
    let mut seen = BTreeMap::new();
    for p in ps {
        let f = process(p, extra);
        if f.class != Class::Expected {
            seen.entry(f.key.clone()).or_insert(f);
        }
    }
    seen.into_values().collect()
}

/// A sudo rule (a line of /etc/sudoers or /etc/sudoers.d) that names a runner user or group:
/// runner users never get sudo.
pub fn sudoers(file: &str, text: &str) -> Vec<Finding> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| {
            l.split(|c: char| c.is_whitespace() || c == ',' || c == '%' || c == '=')
                .any(runner_user)
        })
        .map(|l| Finding {
            class: Class::Unexpected,
            key: format!("sudo rule in {file}"),
            why: format!("{file} gives a runner user sudo: {l}"),
        })
        .collect()
}

/// Entries of the shared /tmp or /var/tmp owned by a runner user: the runner units have a /tmp
/// of their own (PrivateTmp), so such a file came out of a job some other way.
pub fn temp_files(entries: &[(String, String)]) -> Vec<Finding> {
    entries
        .iter()
        .filter(|(_, owner)| runner_user(owner))
        .map(|(path, owner)| Finding {
            class: Class::Unknown,
            key: format!("file {path}"),
            why: format!(
                "{path} belongs to runner user {owner}; jobs have a /tmp of their own, so it came from elsewhere"
            ),
        })
        .collect()
}

/// Lines an hour above which a runyard unit (or a runner) is reported: a runner writes its
/// listener's and its jobs' hook lines; runyard-master, one line per decision.
pub const RUNYARD_LINES: u64 = 200;
/// The same for any other unit (the OS's own are louder and not runyard's to judge).
pub const OTHER_LINES: u64 = 5000;

/// The journal of the last hour, lines per unit: who writes more than expected.
pub fn journal(lines: &BTreeMap<String, u64>) -> Vec<Finding> {
    lines
        .iter()
        .filter_map(|(unit, n)| {
            let ours = unit.starts_with("runyard") || unit.starts_with("actions.runner.");
            let limit = if ours { RUNYARD_LINES } else { OTHER_LINES };
            (*n > limit).then(|| Finding {
                class: Class::Unknown,
                key: format!("journal of {unit}"),
                why: format!(
                    "{unit} wrote {n} lines to the journal in the last hour (more than {limit})"
                ),
            })
        })
        .collect()
}

/// The journal's size against journald's default limit (10 % of its file system, at most
/// 4 GiB): reported from 80 %.
pub fn journal_size(used: u64, fs_size: u64) -> Option<Finding> {
    let limit = (fs_size / 10).min(4 << 30);
    (limit > 0 && used.saturating_mul(10) >= limit.saturating_mul(8)).then(|| Finding {
        class: Class::Unknown,
        key: "journal size".into(),
        why: format!(
            "the journal takes {} MiB, {} % of journald's default limit ({} MiB; reported from 80 %); journald drops the oldest entries beyond it",
            used >> 20,
            used.saturating_mul(100) / limit,
            limit >> 20
        ),
    })
}

/// The summary of one look, kept for [`trend`].
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Summary {
    /// Unix seconds.
    pub at: i64,
    /// Jobs running at the time.
    pub jobs: u32,
    /// The keys of what was not expected.
    pub findings: BTreeSet<String>,
    /// Amounts that should not grow by themselves (bytes or counts), by name.
    pub amounts: BTreeMap<String, u64>,
}

/// Hours in a row an amount must have grown, with no job at any of them, to be reported.
pub const GROWING: usize = 6;

/// The name of the bytes in use on the file system of a path (followed by the path).
pub const FS_BYTES: &str = "bytes used on the file system of";

/// What the file system's use must have grown by over those hours to be reported. Logs and
/// caches grow by themselves until their own clean-up (the runners' `_diag` for 14 days, the
/// journal for 30), which is no leak; a leak that fills the disk in weeks grows by this much in
/// hours (1 GiB in 6 hours is 4 GiB a day).
pub const FS_GROWTH_MIN: u64 = 1 << 30;

/// Over the summaries (oldest first): what appeared at the last look, and amounts that grew at
/// every one of the last [`GROWING`] looks while no job ran (a job's own use comes and goes; a
/// leak keeps growing when nothing runs). The amounts of [`DAILY`] are left to [`daily`]: they
/// grow a little every hour without any job (each start of a timer's service leaves a memory
/// cgroup that the kernel frees only under memory pressure), and a count of jobs at the hourly
/// looks does not see the jobs between them.
pub fn trend(records: &[Summary]) -> Vec<String> {
    let mut out = vec![];
    let n = records.len();
    if let (Some(prev), Some(last)) = (
        n.checked_sub(2).and_then(|i| records.get(i)),
        records.last(),
    ) {
        for k in last.findings.difference(&prev.findings) {
            out.push(format!("new since the previous look: {k}"));
        }
    }
    let Some(tail) = n.checked_sub(GROWING + 1).and_then(|i| records.get(i..)) else {
        return out;
    };
    if tail.iter().any(|r| r.jobs > 0) {
        return out;
    }
    let Some(last) = records.last() else {
        return out;
    };
    for (name, now) in &last.amounts {
        if DAILY.iter().any(|(d, _)| d == name) {
            continue;
        }
        let series: Vec<Option<u64>> = tail.iter().map(|r| r.amounts.get(name).copied()).collect();
        let grew = series
            .windows(2)
            .all(|w| matches!(w, [Some(a), Some(b)] if b > a));
        let big_enough =
            |first: u64| !name.starts_with(FS_BYTES) || now.saturating_sub(first) >= FS_GROWTH_MIN;
        if grew && let Some(Some(first)) = series.first().filter(|f| f.is_some_and(big_enough)) {
            let by = if name.starts_with(FS_BYTES) {
                format!(", by {} MiB or more in all", FS_GROWTH_MIN >> 20)
            } else {
                String::new()
            };
            out.push(format!(
                "{name} grew at each of the last {GROWING} hourly looks with no job running ({first} -> {now}; reported when it grows at {GROWING} looks in a row with no job{by})"
            ));
        }
    }
    out
}

/// The name of the count of memory cgroups that were removed but are not freed yet: a runner
/// starts again after each job, and the cgroups of its last start stay while page cache they used
/// is held. The kernel frees them under memory pressure, so many is no failure, but a count that
/// grows day after day is reported.
pub const DYING_CGROUPS: &str = "memory cgroups removed but not yet freed";
/// The kernel memory that cannot be reclaimed (SUnreclaim), in bytes.
pub const UNRECLAIMABLE: &str = "kernel memory that cannot be reclaimed bytes";
/// The per-CPU allocations of the kernel (Percpu; dying cgroups hold some), in bytes.
pub const PERCPU: &str = "kernel per-CPU memory bytes";
/// The entries of the shared temporary directories.
pub const TEMP_ENTRIES: &str = "entries in /tmp and /var/tmp";

/// Days in a row an amount of [`DAILY`] must have grown to be reported.
pub const DAYS: usize = 6;

/// Amounts that jobs make grow and that nothing gives back within days: compared one day to the
/// next, jobs or not. Each with how much it must have grown over [`DAYS`] days to be reported
/// (they grow a little by themselves; a leak keeps growing).
pub const DAILY: &[(&str, u64)] = &[
    (DYING_CGROUPS, 2000),
    (UNRECLAIMABLE, 512 << 20),
    (PERCPU, 128 << 20),
    (TEMP_ENTRIES, 50),
];

/// An amount as a person reads it: bytes in MiB, a count as it is.
fn amount(name: &str, v: u64) -> String {
    if name.ends_with(" bytes") {
        format!("{} MiB", v >> 20)
    } else {
        v.to_string()
    }
}

/// Over the summaries (oldest first): the amounts of [`DAILY`] that grew from each day to the next
/// for the last [`DAYS`] days, by at least their minimum. A day is the newest look at most 3 hours
/// older than a whole number of days before the last look; with a day missing, nothing is said.
pub fn daily(records: &[Summary]) -> Vec<String> {
    let mut out = vec![];
    let Some(last) = records.last() else {
        return out;
    };
    let mut days = vec![];
    for d in (0..=DAYS as i64).rev() {
        let at = last.at - d * 86400;
        match records
            .iter()
            .rev()
            .find(|r| r.at <= at && r.at > at - 3 * 3600)
        {
            Some(r) => days.push(r),
            None => return out,
        }
    }
    for (name, min) in DAILY {
        let series: Vec<Option<u64>> = days.iter().map(|r| r.amounts.get(*name).copied()).collect();
        let grew = series
            .windows(2)
            .all(|w| matches!(w, [Some(a), Some(b)] if b > a));
        if let (true, Some(Some(first)), Some(Some(now))) = (grew, series.first(), series.last())
            && now.saturating_sub(*first) >= *min
        {
            out.push(format!(
                "{name} grew every day for the last {DAYS} days ({first} -> {now}; reported when it grows every day for {DAYS} days, by {} or more in all)",
                amount(name, *min)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, user: &str, cg: &str, comm: &str) -> Proc {
        Proc {
            pid,
            ppid: 1,
            user: user.into(),
            cgroup: cg.into(),
            comm: comm.into(),
        }
    }

    #[test]
    fn processes_are_sorted_against_the_list() {
        let none = BTreeSet::new();
        let c = |x: &Proc| process(x, &none).class;
        assert_eq!(
            c(&p(812, "root", "/system.slice/ssh.service", "sshd")),
            Class::Expected
        );
        assert_eq!(
            c(&p(9, "root", "/system.slice/getty@tty1.service", "agetty")),
            Class::Expected
        );
        assert_eq!(
            c(&p(
                9,
                "root",
                "/system.slice/systemd-journald.service",
                "systemd-journal"
            )),
            Class::Expected
        );
        assert_eq!(
            c(&p(
                9,
                "root",
                "/system.slice/netplan-wpa-wlan0.service",
                "wpa_supplicant"
            )),
            Class::Expected
        );
        assert_eq!(
            c(&p(
                9,
                "root",
                "/system.slice/netplan-wpa-wlan0.service",
                "sh"
            )),
            Class::Unknown
        );
        assert_eq!(
            c(&p(
                9,
                "root",
                "/runyard.slice/runyard-system.slice/runyard-probe-lists-77.service",
                "runyard"
            )),
            Class::Expected
        );
        assert_eq!(c(&p(1, "root", "/init.scope", "systemd")), Class::Expected);
        assert_eq!(
            c(&Proc {
                ppid: 2,
                ..p(40, "root", "/", "kworker/0:1")
            }),
            Class::Expected
        );
        assert_eq!(
            c(&p(
                5,
                "admin",
                "/user.slice/user-1000.slice/session-3.scope",
                "bash"
            )),
            Class::Expected
        );
        let job = "/runyard.slice/runyard-example_A_jl_1a2b3c.slice/runyard-runner@example.A.jl.1.service";
        assert_eq!(c(&p(77, "ry-a-jl-1a2b3-1", job, "julia")), Class::Expected);
        assert_eq!(c(&p(78, "root", job, "runyard")), Class::Expected);
        assert_eq!(c(&p(79, "root", job, "bash")), Class::Unknown);
        assert_eq!(
            c(&p(
                80,
                "root",
                "/runyard.slice/runyard-system.slice/runyard-master.service",
                "curl"
            )),
            Class::Expected
        );
        // a runner user outside its unit: across a boundary
        let f = process(
            &p(
                81,
                "ry-a-jl-1a2b3-1",
                "/user.slice/user-1000.slice/session-3.scope",
                "sleep",
            ),
            &none,
        );
        assert_eq!(f.class, Class::Unexpected);
        assert!(f.why.contains("outside the runners' units"), "{}", f.why);
        assert_eq!(
            c(&p(82, "gha-a", "/system.slice/cron.service", "sh")),
            Class::Unexpected
        );
        // a service nobody declared
        let f = process(
            &p(90, "root", "/system.slice/docker.service", "dockerd"),
            &none,
        );
        assert_eq!(f.class, Class::Unknown);
        assert!(
            f.why.contains("expected-services docker:<reason>"),
            "{}",
            f.why
        );
        let extra: BTreeSet<String> = ["docker".to_string()].into();
        assert_eq!(
            process(
                &p(90, "root", "/system.slice/docker.service", "dockerd"),
                &extra
            )
            .class,
            Class::Expected
        );
        assert_eq!(
            c(&p(91, "root", "/machine.slice/vm.scope", "qemu")),
            Class::Unknown
        );
        // one finding per key
        let ps = vec![
            p(90, "root", "/system.slice/docker.service", "dockerd"),
            p(
                91,
                "root",
                "/system.slice/docker.service",
                "containerd-shim",
            ),
            p(812, "root", "/system.slice/ssh.service", "sshd"),
        ];
        assert_eq!(processes(&ps, &none).len(), 1);
    }

    #[test]
    fn sudo_for_a_runner_user_and_their_files_in_tmp() {
        let f = sudoers(
            "/etc/sudoers.d/ci",
            "# ry-x ALL=(ALL) ALL\nry-x ALL=(ALL) NOPASSWD: ALL\nadmin ALL=(ALL) ALL\n%gha-a ALL=(ALL) ALL\n",
        );
        assert_eq!(f.len(), 2);
        assert!(f.iter().all(|x| x.class == Class::Unexpected));
        assert!(
            sudoers(
                "/etc/sudoers",
                "Defaults env_reset\n%sudo ALL=(ALL:ALL) ALL\n"
            )
            .is_empty()
        );
        let t = temp_files(&[
            ("/tmp/x".into(), "ry-a-1".into()),
            ("/tmp/y".into(), "root".into()),
        ]);
        assert_eq!(t.len(), 1);
        assert_eq!(t.first().map(|x| x.class), Some(Class::Unknown));
    }

    fn s(at: i64, jobs: u32, findings: &[&str], tmp: u64) -> Summary {
        Summary {
            at,
            jobs,
            findings: findings.iter().map(|x| x.to_string()).collect(),
            amounts: [("tmp entries".to_string(), tmp)].into(),
        }
    }

    #[test]
    fn what_appeared_and_what_keeps_growing_with_no_job() {
        let r = vec![s(0, 0, &["a"], 1), s(1, 0, &["a", "b"], 1)];
        assert_eq!(
            trend(&r),
            vec!["new since the previous look: b".to_string()]
        );
        let grow: Vec<Summary> = (0..=GROWING as i64)
            .map(|i| s(i, 0, &[], 10 + i as u64))
            .collect();
        assert_eq!(
            trend(&grow),
            vec![format!(
                "tmp entries grew at each of the last {GROWING} hourly looks with no job running (10 -> 16; reported when it grows at {GROWING} looks in a row with no job)"
            )]
        );
        // a job in between: its use comes and goes
        let mut busy = grow.clone();
        if let Some(x) = busy.get_mut(3) {
            x.jobs = 1;
        }
        assert!(trend(&busy).is_empty());
        // flat once: not a steady growth
        let mut flat = grow.clone();
        if let Some(x) = flat.get_mut(4) {
            x.amounts.insert("tmp entries".into(), 13);
        }
        assert!(trend(&flat).is_empty());
        assert!(trend(&[]).is_empty());
    }

    #[test]
    fn amounts_judged_by_the_day_are_not_judged_by_the_hour() {
        // timers' services leave dying memory cgroups every hour with no job at all
        let grow: Vec<Summary> = (0..=GROWING as i64)
            .map(|i| Summary {
                at: i * 3600,
                amounts: DAILY
                    .iter()
                    .map(|(name, _)| (name.to_string(), 400 + 10 * i as u64))
                    .collect(),
                ..Summary::default()
            })
            .collect();
        assert!(trend(&grow).is_empty());
        assert!(!DAILY.is_empty());
    }

    #[test]
    fn the_file_system_grows_by_itself_a_little_and_a_leak_a_lot() {
        let fs = format!("{FS_BYTES} /srv/runyard");
        let at = |i: i64, bytes: u64| Summary {
            at: i,
            jobs: 0,
            findings: BTreeSet::new(),
            amounts: [(fs.clone(), bytes)].into(),
        };
        // 77 MB in 6 hours (logs that are kept for days): not reported
        let slow: Vec<Summary> = (0..=GROWING as i64)
            .map(|i| at(i, 29_547_388_928 + i as u64 * 12_000_000))
            .collect();
        assert!(trend(&slow).is_empty());
        // 2 GiB in 6 hours: reported
        let fast: Vec<Summary> = (0..=GROWING as i64)
            .map(|i| at(i, 29_547_388_928 + i as u64 * 360_000_000))
            .collect();
        let said = trend(&fast);
        assert_eq!(said.len(), 1);
        // the warning says what it is judged by
        assert!(
            said.iter()
                .all(|w| w.ends_with("by 1024 MiB or more in all)")),
            "{said:?}"
        );
    }

    #[test]
    fn loud_units_and_a_full_journal() {
        let l: BTreeMap<String, u64> = [
            ("runyard-runner@example.a.1.service".to_string(), 201),
            ("runyard-master.service".to_string(), 12),
            ("secureboot-db.service".to_string(), 1244),
            ("noisy.service".to_string(), 9000),
        ]
        .into();
        let keys: Vec<String> = journal(&l).into_iter().map(|f| f.key).collect();
        assert_eq!(
            keys,
            vec![
                "journal of noisy.service",
                "journal of runyard-runner@example.a.1.service"
            ]
        );
        assert!(journal_size(300 << 20, 4 << 30).is_none());
        assert!(journal_size(330 << 20, 4 << 30).is_some());
        assert!(journal_size(3500 << 20, 100 << 30).is_some());
        assert!(journal_size(1, 0).is_none());
    }

    #[test]
    fn unneeded_services_are_named_unless_declared_or_in_use() {
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        let active = set(&["ModemManager", "upower", "snapd", "ssh"]);
        let names = |v: Vec<(&'static str, &'static str)>| {
            v.into_iter().map(|(n, _)| n).collect::<Vec<_>>()
        };
        assert_eq!(
            names(unneeded(
                &active,
                &["core24".into(), "snapd".into()],
                &set(&[])
            )),
            ["ModemManager", "upower", "snapd"]
        );
        // a snap of the administrator's: snapd is needed
        assert_eq!(
            names(unneeded(&active, &["lxd".into()], &set(&["upower"]))),
            ["ModemManager"]
        );
    }

    fn day(at: i64, dying: u64) -> Summary {
        let mut s = Summary {
            at,
            ..Summary::default()
        };
        s.amounts.insert(DYING_CGROUPS.to_string(), dying);
        s
    }

    #[test]
    fn what_grows_day_after_day_is_reported() {
        // hourly looks for 7 days, with jobs: the count grows by 500 a day
        let grows: Vec<Summary> = (0..=7 * 24)
            .map(|h| {
                let mut s = day(h * 3600, 1000 + (h as u64) * 500 / 24);
                s.jobs = 1;
                s
            })
            .collect();
        let said = daily(&grows);
        assert_eq!(said.len(), 1);
        assert!(
            said.iter().all(|w| w.ends_with(&format!(
                "; reported when it grows every day for {DAYS} days, by 2000 or more in all)"
            ))),
            "{said:?}"
        );
        // the same with one day where it fell (the kernel freed them)
        let mut freed = grows.clone();
        for s in freed.iter_mut().skip(3 * 24).take(24) {
            s.amounts.insert(DYING_CGROUPS.to_string(), 10);
        }
        assert!(daily(&freed).is_empty());
        // growing, but by less than its minimum
        let slow: Vec<Summary> = (0..=7 * 24)
            .map(|h| day(h * 3600, 1000 + h as u64))
            .collect();
        assert!(daily(&slow).is_empty());
        // fewer than DAYS days of looks: nothing is said
        let short: Vec<Summary> = (0..=3 * 24)
            .map(|h| day(h * 3600, (h as u64) * 1000))
            .collect();
        assert!(daily(&short).is_empty());
        assert!(daily(&[]).is_empty());
    }
}
