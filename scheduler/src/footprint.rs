//! What runyard leaves on a host, in one place: its footprint.
//!
//! runyard makes things of many kinds on a host: unit files and units, users and groups, a
//! directory per runner, network namespaces, links and an nftables table, names in its own
//! directories. Each kind has names by which a thing is runyard's ([`ours`]), now or in an older
//! version. The host says what it should have (from its root-owned runner records and the
//! manifests of the releases it keeps); this module sorts what the host has against that:
//!
//! - a thing named as runyard's that nothing on the host accounts for is unknown: a leftover of a
//!   removed runner, of an interrupted step, or of an older version (said as such);
//! - a thing a recorded runner must have and does not is unknown too (the views of a runner
//!   disagree);
//! - a thing that crosses a boundary runyard keeps fails (a runner user that lingers, has a
//!   crontab, or keeps shared memory outside its unit).
//!
//! What is not named as runyard's is not judged here: the processes and services of the OS are
//! sorted in [`crate::inventory`]. Like there, nothing is passed over in silence: what this
//! module cannot place is reported, never assumed fine.

use crate::inventory::{Class, Finding, runner_user};
use std::collections::{BTreeMap, BTreeSet};

/// The kinds of things runyard makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A file or directory in the systemd directory (a unit, a drop-in directory).
    UnitFile,
    /// A unit systemd has loaded (files or runtime: slices, instances).
    Unit,
    /// A user in the passwd database.
    User,
    /// A group in the group database.
    Group,
    /// An entry of the runners' root directory.
    RunnerDir,
    /// A network namespace (`ip netns`).
    Netns,
    /// A network link.
    Link,
    /// An nftables table, as `family name`.
    NftTable,
    /// A name in one of runyard's own directories, as `dir/name`.
    Place,
    /// An entry of a system directory (/opt, /var/lib, /etc, ...), by its path: runyard's own
    /// directories, and what an older version kept beside them.
    SystemPath,
    /// A user whose systemd manager lingers.
    Linger,
    /// A user with a crontab.
    Crontab,
    /// An entry of /dev/shm, by its owner and name (`owner name`).
    Shm,
    /// A file of /run/runyard-seats about one runner (its seat, standby, grant, ...): its name
    /// ends in the runner unit's name, after its kind (`wait.<unit>`). Also what root wrote for
    /// one runner's job hooks, by its path (`/run/runyard-job/seat.<unit>`).
    SeatRecord,
}

impl Kind {
    /// The kind in words, for a finding.
    pub fn words(self) -> &'static str {
        match self {
            Kind::UnitFile => "unit file",
            Kind::Unit => "unit",
            Kind::User => "user",
            Kind::Group => "group",
            Kind::RunnerDir => "runner directory",
            Kind::Netns => "network namespace",
            Kind::Link => "network link",
            Kind::NftTable => "nftables table",
            Kind::Place | Kind::SystemPath => "file",
            Kind::Linger => "lingering user",
            Kind::Crontab => "crontab",
            Kind::Shm => "shared memory",
            Kind::SeatRecord => "seat file",
        }
    }
}

/// One thing as the host shows it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Seen {
    pub kind: Kind,
    pub name: String,
}

impl Seen {
    pub fn new(kind: Kind, name: impl Into<String>) -> Seen {
        Seen {
            kind,
            name: name.into(),
        }
    }
}

/// What the host should have, by kind. `allowed`: what may be there. `required`: what must be
/// there (each is also allowed): the views of a recorded runner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expected {
    pub allowed: BTreeMap<Kind, BTreeSet<String>>,
    pub required: BTreeMap<Kind, BTreeSet<String>>,
    /// Names of runyard's own places that an older version kept and this one removes at its next
    /// update (`dir/name`).
    pub retired: BTreeSet<String>,
}

impl Expected {
    pub fn allow(&mut self, kind: Kind, name: impl Into<String>) {
        self.allowed.entry(kind).or_default().insert(name.into());
    }

    pub fn require(&mut self, kind: Kind, name: impl Into<String>) {
        let n = name.into();
        self.allow(kind, n.clone());
        self.required.entry(kind).or_default().insert(n);
    }

    fn allows(&self, kind: Kind, name: &str) -> bool {
        self.allowed.get(&kind).is_some_and(|s| s.contains(name))
    }
}

/// Whose a thing is by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// runyard's, as this version names things.
    Runyard,
    /// runyard's under an older name: the words say which.
    Older(&'static str),
}

/// Names an older runyard gave, by prefix: (prefix, which version).
pub const OLDER_NAMES: &[(&str, &str)] = &[
    ("lab-runner", "lab-runner, the name of runyard before 0.16"),
    ("gha-", "the runner users of runyard before 0.10"),
    (
        "actions.runner.",
        "the units of actions/runner's svc.sh, used by runyard before 0.10",
    ),
];

/// Whose `name` of `kind` is: runyard's (now or before), or None when the name is not one
/// runyard gives (then it is the OS's or another program's, judged elsewhere).
pub fn ours(kind: Kind, name: &str) -> Option<Owner> {
    // what an older version named, whatever the kind
    let bare = match kind {
        Kind::NftTable => name.rsplit(' ').next().unwrap_or(name),
        Kind::Place | Kind::SystemPath => name.rsplit('/').next().unwrap_or(name),
        _ => name,
    };
    if let Some((_, by)) = OLDER_NAMES.iter().find(|(p, _)| bare.starts_with(p)) {
        return Some(Owner::Older(by));
    }
    let now = match kind {
        Kind::UnitFile | Kind::Unit => name.starts_with("runyard"),
        Kind::User | Kind::Group | Kind::Netns => name.starts_with("ry-"),
        Kind::Link => name == "ry0" || name.starts_with("ryv"),
        Kind::NftTable => bare == "runyard",
        // everything in runyard's directories is runyard's
        Kind::RunnerDir | Kind::Place | Kind::SeatRecord => true,
        Kind::SystemPath => bare.starts_with("runyard"),
        Kind::Linger | Kind::Crontab => runner_user(name),
        Kind::Shm => name.split(' ').next().is_some_and(runner_user),
    };
    now.then_some(Owner::Runyard)
}

/// Kinds a runner user must never have: each is a way to outlive the runner's unit (a manager
/// that lingers starts its own services, a crontab runs later, shared memory stays). The units
/// have PrivateIPC, so shared memory of a runner user came out of a job some other way.
fn boundary(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Linger => Some(
            "its systemd user manager lingers and can start services outside the runner's unit",
        ),
        Kind::Crontab => Some("it has a crontab, which runs commands outside the runner's unit"),
        Kind::Shm => Some(
            "it keeps a file in the host's /dev/shm, though its unit has shared memory of its own",
        ),
        _ => None,
    }
}

/// Sort what the host has against what it should have. One finding per thing, sorted.
pub fn sort(seen: &[Seen], exp: &Expected) -> Vec<Finding> {
    let mut out = BTreeSet::new();
    let present: BTreeSet<(Kind, &str)> = seen.iter().map(|s| (s.kind, s.name.as_str())).collect();
    for s in seen {
        let what = s.kind.words();
        let key = format!("{what} {}", s.name);
        let Some(owner) = ours(s.kind, &s.name) else {
            continue;
        };
        if let Some(why) = boundary(s.kind) {
            out.insert(Finding {
                class: Class::Unexpected,
                key,
                why: format!("runner user {}: {why}", s.name),
            });
            continue;
        }
        if exp.allows(s.kind, &s.name) {
            continue;
        }
        let why = match owner {
            Owner::Older(by) => format!(
                "{what} {} has a name of {by}, which runyard no longer uses: an older version left it; runyard leaves it alone (remove it if nothing else needs it)",
                s.name
            ),
            Owner::Runyard if s.kind == Kind::Place && exp.retired.contains(&s.name) => format!(
                "{} was kept by an older runyard and is no longer used; the next update removes it",
                s.name
            ),
            Owner::Runyard => format!(
                "{what} {} is named as runyard's, but no runner recorded on this host and no release kept here accounts for it: a leftover (of a removed runner, an interrupted step or a release from before manifests); runyard leaves it alone",
                s.name
            ),
        };
        out.insert(Finding {
            class: Class::Unknown,
            key,
            why,
        });
    }
    for (kind, names) in &exp.required {
        for n in names {
            if !present.contains(&(*kind, n.as_str())) {
                out.insert(Finding {
                    class: Class::Unknown,
                    key: format!("missing {} {n}", kind.words()),
                    why: format!(
                        "{} {n} is missing, though a runner recorded on this host needs it (its record and the host disagree)",
                        kind.words()
                    ),
                });
            }
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(seen: &[(Kind, &str)]) -> Vec<Seen> {
        seen.iter().map(|(k, n)| Seen::new(*k, *n)).collect()
    }

    fn keys(f: &[Finding]) -> Vec<(Class, String)> {
        f.iter().map(|f| (f.class, f.key.clone())).collect()
    }

    #[test]
    fn names_say_whose_a_thing_is() {
        assert_eq!(
            ours(Kind::Unit, "runyard-master.service"),
            Some(Owner::Runyard)
        );
        assert_eq!(ours(Kind::Unit, "ssh.service"), None);
        assert_eq!(ours(Kind::User, "ry-paper-abc123-1"), Some(Owner::Runyard));
        assert_eq!(ours(Kind::User, "ops"), None);
        assert!(matches!(
            ours(Kind::Unit, "lab-runner-os-update.timer"),
            Some(Owner::Older(_))
        ));
        assert!(matches!(
            ours(Kind::User, "gha-paper-1"),
            Some(Owner::Older(_))
        ));
        assert!(matches!(
            ours(Kind::Place, "/var/lib/lab-runner"),
            Some(Owner::Older(_))
        ));
        assert!(matches!(
            ours(Kind::SystemPath, "/opt/lab-runner"),
            Some(Owner::Older(_))
        ));
        assert_eq!(ours(Kind::SystemPath, "/opt/runyard"), Some(Owner::Runyard));
        assert_eq!(ours(Kind::SystemPath, "/opt/containerd"), None);
        assert_eq!(ours(Kind::Link, "ry0"), Some(Owner::Runyard));
        assert_eq!(ours(Kind::Link, "ryv7"), Some(Owner::Runyard));
        assert_eq!(ours(Kind::Link, "eth0"), None);
        assert_eq!(ours(Kind::NftTable, "inet runyard"), Some(Owner::Runyard));
        assert_eq!(ours(Kind::NftTable, "inet filter"), None);
        assert_eq!(ours(Kind::Linger, "ops"), None);
        assert_eq!(ours(Kind::Shm, "ry-paper-abc123-1 x"), Some(Owner::Runyard));
        assert_eq!(ours(Kind::Shm, "root x"), None);
    }

    #[test]
    fn what_the_host_accounts_for_is_not_reported() {
        let mut e = Expected::default();
        e.require(Kind::User, "ry-paper-abc123-1");
        e.allow(Kind::Unit, "runyard-master.service");
        let seen = host(&[
            (Kind::User, "ry-paper-abc123-1"),
            (Kind::User, "ops"),
            (Kind::Unit, "runyard-master.service"),
            (Kind::Unit, "ssh.service"),
        ]);
        assert!(sort(&seen, &e).is_empty());
    }

    #[test]
    fn leftovers_and_older_names_are_unknown() {
        let mut e = Expected::default();
        e.allow(Kind::Unit, "runyard-master.service");
        let seen = host(&[
            (Kind::Unit, "runyard-old_name.slice"),
            (Kind::Unit, "lab-runner-os-update.timer"),
            (Kind::User, "ry-gone-abc123-2"),
            (Kind::Netns, "ry-gone.2"),
            (Kind::Link, "ryv9"),
        ]);
        let f = sort(&seen, &e);
        assert_eq!(f.len(), 5);
        assert!(f.iter().all(|f| f.class == Class::Unknown));
        let older = f
            .iter()
            .find(|f| f.key.contains("lab-runner"))
            .map(|f| f.why.as_str());
        assert!(older.is_some_and(|w| w.contains("older version")));
    }

    #[test]
    fn a_retired_place_is_said_to_go_at_the_next_update() {
        let mut e = Expected::default();
        e.retired.insert("/var/lib/runyard/token-expiry".into());
        let seen = host(&[
            (Kind::Place, "/var/lib/runyard/token-expiry"),
            (Kind::Place, "/var/lib/runyard/mystery"),
        ]);
        let f = sort(&seen, &e);
        assert_eq!(f.len(), 2);
        let w = |k: &str| f.iter().find(|f| f.key.ends_with(k)).map(|f| f.why.clone());
        assert!(w("token-expiry").is_some_and(|w| w.contains("next update removes it")));
        assert!(w("mystery").is_some_and(|w| w.contains("leftover")));
    }

    #[test]
    fn a_recorded_runner_missing_a_view_is_reported() {
        let mut e = Expected::default();
        e.require(Kind::RunnerDir, "example.paper.1");
        e.require(Kind::User, "ry-paper-abc123-1");
        let seen = host(&[(Kind::RunnerDir, "example.paper.1")]);
        assert_eq!(
            keys(&sort(&seen, &e)),
            vec![(Class::Unknown, "missing user ry-paper-abc123-1".to_string())]
        );
    }

    #[test]
    fn a_runner_user_outliving_its_unit_fails() {
        let mut e = Expected::default();
        // even an allowed user may not linger
        e.require(Kind::User, "ry-paper-abc123-1");
        let seen = host(&[
            (Kind::User, "ry-paper-abc123-1"),
            (Kind::Linger, "ry-paper-abc123-1"),
            (Kind::Crontab, "ry-paper-abc123-1"),
            (Kind::Shm, "ry-paper-abc123-1 sem.x"),
            (Kind::Linger, "ops"),
        ]);
        let f = sort(&seen, &e);
        assert_eq!(f.len(), 3);
        assert!(f.iter().all(|f| f.class == Class::Unexpected));
    }

    #[test]
    fn a_seat_record_of_a_runner_without_a_record_is_a_leftover() {
        let (kept, gone) = (
            "runyard-runner@acme.app.1.service",
            "runyard-runner@acme.old.2.service",
        );
        let (kept, gone) = (format!("wait.{kept}"), format!("queue.{gone}"));
        let mut e = Expected::default();
        e.allow(Kind::SeatRecord, kept.clone());
        let f = sort(
            &host(&[(Kind::SeatRecord, &kept), (Kind::SeatRecord, &gone)]),
            &e,
        );
        assert_eq!(
            keys(&f),
            vec![(Class::Unknown, format!("seat file {gone}"))]
        );
        assert!(f[0].why.contains("a leftover"), "{}", f[0].why);
    }
}
