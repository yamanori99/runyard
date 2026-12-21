//! What runyard left on this host, as the host shows it, and what its records account for
//! (runyard_scheduler::footprint sorts the one against the other).
//!
//! Accounted for: each runner recorded in /etc/runyard/instances (its user and group, its
//! directory, its unit, drop-in directory and slice, its network namespace and link when it has
//! one), the units and names of every release kept in /opt/runyard/releases (their manifests),
//! and what job-network = isolated adds (the bridge and the host's nftables table). Everything
//! else named as runyard's is a leftover.
//!
//! Files are read below the host's root (a test root in tests); what only a command or the
//! running kernel shows (the units systemd has loaded, the nftables tables) is looked at on the
//! real host only.

use crate::host::manifest::{self, ETC, Manifest, OPT, VAR};
use crate::sys::{self, Host};
use runyard_scheduler::footprint::{Expected, Kind, Seen};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The names in a directory (none when it cannot be read).
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// The first field of each line of a colon-separated database (/etc/passwd, /etc/group).
fn db_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split(':').next())
        .filter(|n| !n.is_empty() && !n.starts_with('#'))
        .map(String::from)
        .collect()
}

fn uids(passwd: &str) -> BTreeMap<u32, String> {
    passwd
        .lines()
        .filter_map(|l| {
            let mut w = l.split(':');
            let name = w.next()?;
            let uid = w.nth(1)?.parse().ok()?;
            Some((uid, name.to_string()))
        })
        .collect()
}

/// The system directories looked at for runyard's own directories and what an older version kept
/// beside them (by name: `ours` decides).
pub const SYSTEM_DIRS: &[&str] = &[
    "/",
    "/opt",
    "/srv",
    "/etc",
    "/var/lib",
    "/var/log",
    "/var/cache",
    "/usr/local/bin",
    "/usr/local/lib",
    "/home",
];

/// Where runyard-master and the runners' units keep the seats (host/master/seats.rs).
const SEATS: &str = "/run/runyard-seats";

/// Where root tells each runner's job hooks what they need to know (host/master/job_files.rs).
const JOB: &str = "/run/runyard-job";

/// The files about single runners in the seats' directory (by their names) and in the job
/// hooks' (by their paths), each with its unit.
fn runner_files(host: &Host) -> Vec<(String, String)> {
    let mut all = seat_files(&names(&host.p(SEATS)));
    all.extend(
        seat_files(&names(&host.p(JOB)))
            .into_iter()
            .map(|(n, u)| (format!("{JOB}/{n}"), u)),
    );
    all
}

/// The files of the seats' directory about one runner: those whose name ends in a runner unit's
/// name (`wait.<unit>`, `grant.<unit>`, `env.<unit>`, ...), with that unit. A removed runner's
/// files held the host's free seat for a day (2026-12-18).
fn seat_files(names: &[String]) -> Vec<(String, String)> {
    names
        .iter()
        .filter_map(|n| {
            let u = &n[n.find(crate::runner_names::UNIT_PREFIX)?..];
            crate::instance::valid_unit(u).then(|| (n.clone(), u.to_string()))
        })
        .collect()
}

/// The keys of the runners recorded on the host (`<key>.unit` in /etc/runyard/instances).
pub fn recorded(host: &Host) -> Vec<String> {
    names(&host.p("/etc/runyard/instances"))
        .into_iter()
        .filter_map(|n| n.strip_suffix(".unit").map(String::from))
        .collect()
}

/// The manifests of the releases kept on the host.
fn kept_manifests(host: &Host) -> Vec<Manifest> {
    let releases = host.p(format!("{OPT}/releases"));
    names(&releases)
        .into_iter()
        .filter_map(|id| manifest::read(&releases.join(id).join(manifest::FILE)))
        .collect()
}

/// What the host's records account for.
pub fn expected(host: &Host, conf: &sys::Conf) -> Expected {
    let mut e = Expected::default();
    let kept = kept_manifests(host);
    // the releases: their units (and drop-in directories), their names in runyard's places
    let mut kept_names: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for m in &kept {
        for u in &m.units {
            e.allow(Kind::UnitFile, u.clone());
            e.allow(Kind::UnitFile, format!("{u}.d"));
            if !u.contains("@.") {
                e.allow(Kind::Unit, u.clone());
            }
        }
        for dir in [OPT, VAR, ETC] {
            for n in m.names_in(dir) {
                e.allow(Kind::Place, format!("{dir}/{n}"));
                kept_names.entry(dir).or_default().push(n);
            }
        }
    }
    // runyard's own directories (and the runners' root)
    for d in [OPT, VAR, ETC, "/var/log/runyard", "/usr/local/bin/runyard"] {
        e.allow(Kind::SystemPath, d);
    }
    e.allow(Kind::SystemPath, conf.runner_root());
    // a host whose releases have no manifest yet (from before 0.22): its places are not judged
    if kept.is_empty() {
        for dir in [OPT, VAR, ETC] {
            for n in names(&host.p(dir)) {
                e.allow(Kind::Place, format!("{dir}/{n}"));
            }
        }
    }
    for (dir, n) in manifest::RETIRED {
        if !kept_names.get(dir).is_some_and(|v| v.contains(n)) {
            e.retired.insert(format!("{dir}/{n}"));
        }
    }
    // the transient units runyard starts (systemd-run)
    for u in manifest::TRANSIENT_UNITS {
        e.allow(Kind::Unit, *u);
    }
    // each recorded runner
    let isolated = crate::host::netns::isolated(conf);
    let index = host.p(format!("{}/index", crate::host::netns::dir().display()));
    let seat_files_here = runner_files(host);
    for key in recorded(host) {
        e.require(Kind::RunnerDir, key.clone());
        let unit = crate::instance::unit_for(&key);
        e.require(Kind::UnitFile, format!("{unit}.d"));
        for (f, u) in &seat_files_here {
            if *u == unit {
                e.allow(Kind::SeatRecord, f.clone());
            }
        }
        e.allow(Kind::Unit, unit);
        e.allow(Kind::Unit, format!("runyard-netns@{key}.service"));
        if let Some(name) = crate::runner_names::RunnerName::from_key(&key) {
            e.require(Kind::User, name.user());
            e.require(Kind::Group, name.user());
            e.require(Kind::UnitFile, name.slice());
            e.allow(Kind::Unit, name.slice());
        }
        e.allow(Kind::Netns, crate::host::netns::name(&key));
        if let Ok(n) = fs::read_to_string(index.join(&key)) {
            e.allow(Kind::Link, format!("ryv{}", n.trim()));
        }
    }
    // the namespace and link of the network check
    let probe = crate::host::netns::PROBE;
    e.allow(Kind::Netns, crate::host::netns::name(probe));
    if let Ok(n) = fs::read_to_string(index.join(probe)) {
        e.allow(Kind::Link, format!("ryv{}", n.trim()));
    }
    // job-network = isolated: the bridge and the host's table; the template's drop-in
    let any_ns = names(&host.p("/run/netns"))
        .iter()
        .any(|n| n.starts_with("ry-"));
    if isolated || any_ns {
        e.allow(Kind::Link, crate::host::netns::BRIDGE);
        e.allow(Kind::NftTable, "inet runyard");
    }
    e.allow(
        Kind::UnitFile,
        format!("{}.d", crate::host::embedded::TEMPLATE_UNIT_NAME),
    );
    e
}

/// The units of `systemctl list-units --all --plain --no-legend --full` that are not inactive: an
/// inactive unit holds nothing (systemd only remembers it, as an instance of a template or a unit
/// whose file is gone), and its files are judged as unit files.
pub fn loaded_units(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let (name, _load, active) = (w.next()?, w.next()?, w.next()?);
            (active != "inactive").then(|| name.to_string())
        })
        .collect()
}

/// What the host has: everything named as runyard's is sorted by the caller.
pub fn seen(host: &Host, conf: &sys::Conf) -> Vec<Seen> {
    let mut v = vec![];
    let mut add = |kind: Kind, list: Vec<String>| {
        v.extend(list.into_iter().map(|n| Seen::new(kind, n)));
    };
    add(Kind::UnitFile, names(&host.p("/etc/systemd/system")));
    let passwd = fs::read_to_string(host.p("/etc/passwd")).unwrap_or_default();
    add(Kind::User, db_names(&passwd));
    add(
        Kind::Group,
        db_names(&fs::read_to_string(host.p("/etc/group")).unwrap_or_default()),
    );
    add(Kind::RunnerDir, names(&host.p(conf.runner_root())));
    for dir in [OPT, VAR, ETC] {
        add(
            Kind::Place,
            names(&host.p(dir))
                .into_iter()
                .map(|n| format!("{dir}/{n}"))
                .collect(),
        );
    }
    for dir in SYSTEM_DIRS {
        add(
            Kind::SystemPath,
            names(&host.p(dir))
                .into_iter()
                .map(|n| format!("{}/{n}", dir.trim_end_matches('/')))
                .collect(),
        );
    }
    add(
        Kind::SeatRecord,
        runner_files(host).into_iter().map(|(f, _)| f).collect(),
    );
    add(Kind::Linger, names(&host.p("/var/lib/systemd/linger")));
    add(Kind::Crontab, names(&host.p("/var/spool/cron/crontabs")));
    add(Kind::Netns, names(&host.p("/run/netns")));
    add(Kind::Link, names(&host.p("/sys/class/net")));
    let users = uids(&passwd);
    let shm = host.p("/dev/shm");
    add(
        Kind::Shm,
        names(&shm)
            .into_iter()
            .filter_map(|n| {
                let uid = shm.join(&n).symlink_metadata().ok()?.uid();
                let owner = users.get(&uid).cloned().unwrap_or_else(|| uid.to_string());
                Some(format!("{owner} {n}"))
            })
            .collect(),
    );
    if !host.is_fake() {
        let units = sys::capture(
            "systemctl",
            &["list-units", "--all", "--plain", "--no-legend", "--full"],
        );
        add(Kind::Unit, loaded_units(&units.stdout));
        let tables = sys::capture("nft", &["list", "tables"]);
        add(
            Kind::NftTable,
            tables
                .stdout
                .lines()
                .filter_map(|l| l.trim().strip_prefix("table "))
                .map(String::from)
                .collect(),
        );
    }
    v
}

/// The findings of the footprint, sorted.
pub fn look(host: &Host, conf: &sys::Conf) -> Vec<runyard_scheduler::inventory::Finding> {
    let seen = seen(host, conf);
    let mut e = expected(host, conf);
    // transient units named with a process id
    for s in &seen {
        if s.kind == Kind::Unit
            && manifest::TRANSIENT_PREFIXES
                .iter()
                .any(|p| s.name.starts_with(p))
        {
            e.allow(Kind::Unit, s.name.clone());
        }
    }
    runyard_scheduler::footprint::sort(&seen, &e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use runyard_scheduler::inventory::Class;

    fn write(host: &Host, path: &str, text: &str) {
        let f = host.p(path);
        if let Some(d) = f.parent() {
            fs::create_dir_all(d).unwrap_or_default();
        }
        fs::write(f, text).unwrap_or_default();
    }

    #[test]
    fn the_seats_files_are_read_with_the_runner_they_name() {
        let names: Vec<String> = [
            "wait.runyard-runner@example.old.2.service",
            "grant.runyard-runner@example.old.2.service",
            "env.runyard-runner@example.old.1.service",
            "seat.runyard-runner@example.paper.1.service",
            // not about one runner
            "observation.json",
            "held-back",
            "lock",
            "wait.ssh.service",
        ]
        .iter()
        .map(|n| n.to_string())
        .collect();
        let got: Vec<String> = seat_files(&names)
            .into_iter()
            .map(|(f, u)| format!("{f} {u}"))
            .collect();
        assert_eq!(
            got,
            [
                "wait.runyard-runner@example.old.2.service runyard-runner@example.old.2.service",
                "grant.runyard-runner@example.old.2.service runyard-runner@example.old.2.service",
                "env.runyard-runner@example.old.1.service runyard-runner@example.old.1.service",
                "seat.runyard-runner@example.paper.1.service runyard-runner@example.paper.1.service",
            ]
        );
    }

    #[test]
    fn a_removed_runners_seat_files_are_found() {
        let root = std::env::temp_dir().join(format!("runyard-seatfp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let host = Host::new(Some(root.clone()));
        let conf = sys::Conf::parse("RUNYARD_ROOT=/srv/runyard\n");
        write(&host, "/etc/runyard/instances/example.paper.1.unit", "x\n");
        write(
            &host,
            &format!("{SEATS}/wait.runyard-runner@example.paper.1.service"),
            "1.0\n",
        );
        write(
            &host,
            &format!("{SEATS}/wait.runyard-runner@example.old.2.service"),
            "1.0\n",
        );
        write(
            &host,
            &format!("{SEATS}/grant.runyard-runner@example.old.2.service"),
            "1.0\n",
        );
        // what root wrote for the job hooks of a runner: the same
        for u in ["example.paper.1", "example.old.2"] {
            write(
                &host,
                &format!("{JOB}/stuck.runyard-runner@{u}.service"),
                "x\n",
            );
        }
        let found: Vec<String> = look(&host, &conf)
            .into_iter()
            .filter(|f| f.key.starts_with("seat file"))
            .map(|f| f.key)
            .collect();
        assert_eq!(
            found,
            [
                "seat file /run/runyard-job/stuck.runyard-runner@example.old.2.service",
                "seat file grant.runyard-runner@example.old.2.service",
                "seat file wait.runyard-runner@example.old.2.service"
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn inactive_units_are_left_out() {
        let out = "runyard-master.service loaded active running runyard-master\nrunyard-runner@example.gone.1.service not-found inactive dead runyard-runner@example.gone.1.service\nrunyard-runner@example.gone.2.service loaded inactive dead runyard runner\nrunyard-example_bad.service loaded failed failed x\nrunyard-example_old.slice loaded active active Slice /runyard/example_old\n";
        assert_eq!(
            loaded_units(out),
            [
                "runyard-master.service",
                "runyard-example_bad.service",
                "runyard-example_old.slice"
            ]
        );
    }

    #[test]
    fn what_no_record_or_release_accounts_for_is_unknown() {
        let root = std::env::temp_dir().join(format!("runyard-footprint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let host = Host::new(Some(root.clone()));
        let conf = sys::Conf::parse("RUNYARD_ROOT=/srv/runyard\n");
        // one release kept, one runner recorded with all its views
        let rel = format!("{OPT}/releases/20260101T000000Z-abc1234");
        fs::create_dir_all(host.p(&rel)).unwrap_or_default();
        let m = serde_json::to_string(&Manifest::this_build()).unwrap_or_default();
        write(&host, &format!("{rel}/{}", manifest::FILE), &m);
        let key = "example.paper.1";
        let name = crate::runner_names::RunnerName::from_key(key);
        let user = name.as_ref().map(|n| n.user()).unwrap_or_default();
        let slice = name.as_ref().map(|n| n.slice()).unwrap_or_default();
        write(
            &host,
            &format!("/etc/runyard/instances/{key}.unit"),
            "runyard-runner@example.paper.1.service\n",
        );
        write(
            &host,
            "/etc/passwd",
            &format!(
                "root:x:0:0::/root:/bin/bash\n{user}:x:1001:1001::/srv/runyard/{key}:/bin/bash\nry-gone-abcdef-2:x:1002:1002::/x:/bin/bash\n"
            ),
        );
        write(&host, "/etc/group", &format!("root:x:0:\n{user}:x:1001:\n"));
        fs::create_dir_all(host.p(format!("/srv/runyard/{key}"))).unwrap_or_default();
        let sd = "/etc/systemd/system";
        fs::create_dir_all(host.p(format!("{sd}/runyard-runner@{key}.service.d")))
            .unwrap_or_default();
        for (f, t) in [
            ("runyard-master.service", "x"),
            ("runyard-gone.timer", "x"),
            (
                slice.as_str(),
                "# Written by runyard: the runners example/paper\n",
            ),
            ("lab-runner-os-update.timer", "x"),
            ("ssh.service", "x"),
        ] {
            write(&host, &format!("{sd}/{f}"), t);
        }
        for n in ["series", "leftover", "token-expiry"] {
            write(&host, &format!("{VAR}/{n}"), "");
        }
        write(&host, "/var/lib/systemd/linger/ops", "");
        fs::create_dir_all(host.p("/opt/lab-runner")).unwrap_or_default();
        fs::create_dir_all(host.p("/opt/containerd")).unwrap_or_default();
        let f = look(&host, &conf);
        let got: Vec<(Class, &str)> = f.iter().map(|f| (f.class, f.key.as_str())).collect();
        assert_eq!(
            got,
            [
                (Class::Unknown, "file /opt/lab-runner"),
                (Class::Unknown, "file /var/lib/runyard/leftover"),
                (Class::Unknown, "file /var/lib/runyard/token-expiry"),
                (Class::Unknown, "unit file lab-runner-os-update.timer"),
                (Class::Unknown, "unit file runyard-gone.timer"),
                (Class::Unknown, "user ry-gone-abcdef-2"),
            ],
            "{f:#?}"
        );
        let why = |k: &str| f.iter().find(|f| f.key.ends_with(k)).map(|f| f.why.clone());
        assert!(why("token-expiry").is_some_and(|w| w.contains("next update removes it")));
        assert!(why("lab-runner-os-update.timer").is_some_and(|w| w.contains("older version")));
        // the runner loses its user: the record and the host disagree
        write(&host, "/etc/passwd", "root:x:0:0::/root:/bin/bash\n");
        let f = look(&host, &conf);
        assert!(
            f.iter().any(|f| f.key == format!("missing user {user}")),
            "{f:#?}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
