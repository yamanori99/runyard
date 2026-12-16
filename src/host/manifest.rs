//! What a release places on a host: its manifest. Each release writes one
//! (releases/<id>/manifest.json), so the manifest switches with the release and a rollback has
//! the one of the release it goes back to.
//!
//! - `units` and `files` are placed by the release itself. A switch removes those the release
//!   before had and this one has not (a unit is turned off first); a rollback removes those of the
//!   release it left that the release in use has not, and puts back that release's own units.
//! - `places` are the names runyard keeps in its own directories (state, settings, downloads).
//!   They are needed by every release that lists them, so one is removed only when the last
//!   release kept for a rollback that listed it is pruned, and never in /etc/runyard (settings and
//!   tokens are a person's).
//!
//! A name that no release placed is never removed: `doctor` reports it as unknown.

use crate::host::Paths;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const FILE: &str = "manifest.json";
pub const SCHEMA: u32 = 1;

pub const OPT: &str = "/opt/runyard";
pub const VAR: &str = "/var/lib/runyard";
pub const ETC: &str = "/etc/runyard";

/// The names this version keeps in /opt/runyard.
const OPT_NAMES: &[&str] = &[
    "releases",
    "current",
    "hooks",
    "maintenance",
    // the downloads of actions/runner
    "dist",
    // the checkout and the build of the fallback install (host/install-cli.sh)
    "src",
    "build",
    "bootstrapped-commit",
];

/// The names this version keeps in /var/lib/runyard.
const VAR_NAMES: &[&str] = &[
    ".run-update.lock",
    "deregister",
    "follow",
    "frozen-single",
    "inventory",
    "maintenance",
    "netns-router",
    "os-update",
    "runner",
    "seen",
    "series",
    "served",
    "sync",
    "update",
    "update-result",
    "weights.json",
];

/// The names this version keeps in /etc/runyard.
const ETC_NAMES: &[&str] = &["runyard.conf", "instances", "tokens", "unbadged"];

/// Names an older runyard kept in its own places that this one no longer uses (the footprint
/// reports each as such). A release from before manifests could not list what it placed, so
/// pruning releases never collected these: the next prune removes each that no release kept
/// still lists.
pub const RETIRED: &[(&str, &str)] = &[
    // moved to /run/runyard-scout in 0.22 (#154)
    (VAR, "token-expiry"),
];

/// The transient units runyard starts with systemd-run (by name, or by the start of it for those
/// named with a process id).
pub const TRANSIENT_UNITS: &[&str] = &[
    "runyard-sync.service",
    "runyard-install.service",
    "runyard-update.service",
];
pub const TRANSIENT_PREFIXES: &[&str] = &["runyard-probe-"];

/// Files outside runyard's directories that this version writes whole.
const FILES: &[&str] = &[
    "/usr/local/bin/runyard",
    "/etc/apt/apt.conf.d/52runyard-unattended-upgrades",
    "/etc/needrestart/conf.d/runyard.conf",
    "/etc/modprobe.d/nobeep.conf",
    // job-network = isolated (src/host/netns.rs)
    "/etc/sysctl.d/60-runyard.conf",
    "/etc/systemd/resolved.conf.d/runyard.conf",
];

/// The only directories a file of `files` may be removed from (a manifest is data on the host:
/// it can name nothing else for removal).
const FILE_DIRS: &[&str] = &[
    "/usr/local/bin",
    "/etc/apt/apt.conf.d",
    "/etc/needrestart/conf.d",
    "/etc/modprobe.d",
    "/etc/sysctl.d",
    "/etc/systemd/resolved.conf.d",
];

/// The units this version turns on.
pub const ENABLED: &[&str] = &[
    "runyard-cleanup.timer",
    "runyard-wreck.timer",
    "runyard-os-update.timer",
    "runyard-runner-update.timer",
    "runyard-clock.timer",
    "runyard-probe.timer",
    "runyard-scout.service",
    "runyard-observe.service",
    "runyard-master.service",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    /// unit files in /etc/systemd/system
    pub units: Vec<String>,
    /// the units of `units` that are turned on
    pub enabled: Vec<String>,
    /// files elsewhere, by absolute path
    pub files: Vec<String>,
    /// runyard's directories and the names kept in each
    pub places: BTreeMap<String, Vec<String>>,
}

impl Manifest {
    /// What this build places.
    pub fn this_build() -> Manifest {
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut units: Vec<String> = crate::host::embedded::UNITS
            .iter()
            .map(|(n, _)| n.to_string())
            .collect();
        units.push(crate::host::embedded::TEMPLATE_UNIT_NAME.to_string());
        Manifest {
            schema: SCHEMA,
            units,
            enabled: own(ENABLED),
            files: own(FILES),
            places: BTreeMap::from([
                (OPT.to_string(), own(OPT_NAMES)),
                (VAR.to_string(), own(VAR_NAMES)),
                (ETC.to_string(), own(ETC_NAMES)),
            ]),
        }
    }

    pub fn names_in(&self, dir: &str) -> BTreeSet<&str> {
        self.places
            .get(dir)
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }
}

/// The manifest of release `id`; None for a release from before manifests, or one that does not
/// read.
pub fn of_release(p: &Paths, id: &str) -> Option<Manifest> {
    read(&p.opt.join("releases").join(id).join(FILE))
}

pub fn read(path: &Path) -> Option<Manifest> {
    let t = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Manifest>(&t)
        .ok()
        .filter(|m| m.schema == SCHEMA)
}

/// A unit name runyard may turn off and remove: one of its own, a plain file name.
fn removable_unit(name: &str) -> bool {
    name.starts_with("runyard")
        && !name.contains('/')
        && [".service", ".timer", ".slice", ".path", ".socket"]
            .iter()
            .any(|s| name.ends_with(s))
}

/// A file runyard may remove: in one of FILE_DIRS, by a plain absolute path.
fn removable_file(path: &str) -> bool {
    let p = Path::new(path);
    p.is_absolute()
        && !path.contains("/../")
        && !path.contains("/./")
        && p.parent()
            .is_some_and(|d| FILE_DIRS.iter().any(|f| Path::new(f) == d))
}

/// A name in one of runyard's directories that may be removed: a plain name, not in /etc/runyard.
fn removable_place(dir: &str, name: &str) -> bool {
    (dir == OPT || dir == VAR)
        && !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
}

/// What goes when `to` takes the place of `from`: units and files `from` placed and `to` does
/// not. Only what may be removed (see removable_*).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Retired {
    pub units: Vec<String>,
    pub files: Vec<String>,
}

pub fn retired(from: &Manifest, to: &Manifest) -> Retired {
    Retired {
        units: from
            .units
            .iter()
            .filter(|u| !to.units.contains(u) && removable_unit(u))
            .cloned()
            .collect(),
        files: from
            .files
            .iter()
            .filter(|f| !to.files.contains(f) && removable_file(f))
            .cloned()
            .collect(),
    }
}

/// The names in runyard's directories that go when releases `dropped` are pruned and `kept`
/// stay: listed by a dropped release and by no kept one. Nothing when a kept release has no
/// manifest (what it needs is not known). (directory, name).
pub fn collected(kept: &[Option<Manifest>], dropped: &[Manifest]) -> Vec<(String, String)> {
    if kept.iter().any(Option::is_none) {
        return vec![];
    }
    let kept: Vec<&Manifest> = kept.iter().flatten().collect();
    let mut out = BTreeSet::new();
    for m in dropped {
        for (dir, names) in &m.places {
            for n in names {
                if removable_place(dir, n)
                    && !kept.iter().any(|k| k.names_in(dir).contains(n.as_str()))
                {
                    out.insert((dir.clone(), n.clone()));
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Where a path of a manifest is on this host (tests move runyard's own paths).
pub fn on_host(p: &Paths, abs: &str) -> Option<PathBuf> {
    let a = Path::new(abs);
    let under = |root: &str, to: &Path| a.strip_prefix(root).ok().map(|r| to.join(r));
    if a == Path::new("/usr/local/bin/runyard") {
        return Some(p.usr_bin.clone());
    }
    if let Some(x) = under(OPT, &p.opt).or_else(|| under(VAR, &p.var_lib)) {
        return Some(x);
    }
    if let Some(etc) = p.conf.parent()
        && let Some(x) = under(ETC, etc)
    {
        return Some(x);
    }
    if let Some(x) = under("/etc/systemd/system", &p.systemd_dir) {
        return Some(x);
    }
    // anything else is the system's own place: tests reach it only through RUNYARD_SYSROOT
    if crate::host::testing() {
        let root = crate::host::test_env("RUNYARD_SYSROOT")?;
        return Some(Path::new(&root).join(a.strip_prefix("/").unwrap_or(a)));
    }
    Some(a.to_path_buf())
}

/// Remove the names of [`RETIRED`] that no release of `kept` lists; a line for each. Nothing is
/// removed while a kept release has no manifest (what it uses is not known).
pub fn remove_retired(p: &Paths, kept: &[Option<Manifest>]) -> Vec<String> {
    if kept.iter().any(Option::is_none) {
        return vec![];
    }
    let mut said = vec![];
    for (dir, name) in RETIRED {
        if kept
            .iter()
            .flatten()
            .any(|m| m.names_in(dir).contains(name))
        {
            continue;
        }
        let Some(f) = on_host(p, &format!("{dir}/{name}")) else {
            continue;
        };
        let Ok(m) = fs::symlink_metadata(&f) else {
            continue;
        };
        let r = if m.is_dir() {
            fs::remove_dir_all(&f)
        } else {
            fs::remove_file(&f)
        };
        match r {
            Ok(()) => said.push(format!(
                "removed {dir}/{name} (an older runyard kept it; no release uses it)"
            )),
            Err(e) => said.push(format!("could not remove {}: {e}", f.display())),
        }
    }
    said
}

/// Put the manifest and the unit files of this build into the staged release `dir`.
pub fn stage(dir: &Path) -> Result<(), String> {
    let units = dir.join("units");
    crate::host::mkdir_mode(&units, 0o755).map_err(|e| e.to_string())?;
    for (name, text) in crate::host::embedded::UNITS {
        fs::write(units.join(name), text).map_err(|e| e.to_string())?;
    }
    let m = Manifest::this_build();
    let text = serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?;
    fs::write(dir.join(FILE), format!("{text}\n")).map_err(|e| e.to_string())
}

/// Write the unit files of release `id` to the systemd directory; false for a release from before
/// they were part of it.
pub fn install_units(p: &Paths, id: &str) -> Result<bool, String> {
    let dir = p.opt.join("releases").join(id).join("units");
    let Ok(rd) = fs::read_dir(&dir) else {
        return Ok(false);
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !removable_unit(&name) {
            continue;
        }
        let t = fs::read(e.path()).map_err(|e| e.to_string())?;
        crate::host::write_atomic(&p.systemd_dir.join(&name), &t, 0o644)
            .map_err(|e| e.to_string())?;
    }
    Ok(true)
}

/// Turn off and remove what `from` placed and `to` does not; a line for each.
pub fn retire(p: &Paths, from: &Manifest, to: &Manifest) -> Vec<String> {
    let r = retired(from, to);
    let mut said = vec![];
    for u in &r.units {
        let f = p.systemd_dir.join(u);
        if !f.exists() {
            continue;
        }
        let _ = crate::sys::capture("systemctl", &["disable", "--now", u]);
        match fs::remove_file(&f) {
            Ok(()) => said.push(format!("removed {u} (no longer part of runyard)")),
            Err(e) => said.push(format!("could not remove {}: {e}", f.display())),
        }
    }
    for abs in &r.files {
        let Some(f) = on_host(p, abs) else { continue };
        if fs::symlink_metadata(&f).is_err() {
            continue;
        }
        match fs::remove_file(&f) {
            Ok(()) => said.push(format!("removed {abs} (no longer part of runyard)")),
            Err(e) => said.push(format!("could not remove {}: {e}", f.display())),
        }
    }
    said
}

/// Remove the names of `collected`; a line for each.
pub fn collect(p: &Paths, kept: &[Option<Manifest>], dropped: &[Manifest]) -> Vec<String> {
    let mut said = vec![];
    for (dir, name) in collected(kept, dropped) {
        let Some(f) = on_host(p, &format!("{dir}/{name}")) else {
            continue;
        };
        let Ok(m) = fs::symlink_metadata(&f) else {
            continue;
        };
        let r = if m.is_dir() {
            fs::remove_dir_all(&f)
        } else {
            fs::remove_file(&f)
        };
        match r {
            Ok(()) => said.push(format!("removed {dir}/{name} (no release kept uses it)")),
            Err(e) => said.push(format!("could not remove {}: {e}", f.display())),
        }
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(units: &[&str], files: &[&str], var: &[&str]) -> Manifest {
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Manifest {
            schema: SCHEMA,
            units: own(units),
            enabled: vec![],
            files: own(files),
            places: BTreeMap::from([(VAR.to_string(), own(var))]),
        }
    }

    #[test]
    fn this_build_names_every_unit_it_installs_and_turns_on() {
        let b = Manifest::this_build();
        for (n, _) in crate::host::embedded::UNITS {
            assert!(b.units.iter().any(|u| u == n), "{n}");
        }
        for e in &b.enabled {
            assert!(b.units.contains(e), "{e} is turned on but not installed");
        }
        for f in &b.files {
            assert!(
                removable_file(f),
                "{f} is outside the places a file may be removed from"
            );
        }
        assert_eq!(
            read_back(&b),
            Some(b.clone()),
            "the manifest reads back as written"
        );
    }

    fn read_back(m: &Manifest) -> Option<Manifest> {
        serde_json::from_str(&serde_json::to_string(m).ok()?).ok()
    }

    #[test]
    fn a_switch_removes_what_the_release_before_placed_and_this_one_does_not() {
        let old = m(
            &["runyard-a.timer", "runyard-b.service"],
            &["/etc/modprobe.d/nobeep.conf", "/usr/local/bin/runyard"],
            &[],
        );
        let new = m(&["runyard-b.service"], &["/usr/local/bin/runyard"], &[]);
        assert_eq!(
            retired(&old, &new),
            Retired {
                units: vec!["runyard-a.timer".into()],
                files: vec!["/etc/modprobe.d/nobeep.conf".into()],
            }
        );
        // the same release: nothing
        assert_eq!(retired(&new, &new), Retired::default());
    }

    #[test]
    fn a_manifest_cannot_name_anything_else_for_removal() {
        let evil = m(
            &[
                "sshd.service",
                "runyard-x/../../ssh.service",
                "runyard-ok.timer",
            ],
            &[
                "/etc/passwd",
                "/usr/local/bin/../../etc/shadow",
                "relative/file",
                "/etc/modprobe.d/nobeep.conf",
            ],
            &["..", "a/b", "", "fine"],
        );
        let empty = m(&[], &[], &[]);
        let r = retired(&evil, &empty);
        assert_eq!(r.units, ["runyard-ok.timer"]);
        assert_eq!(r.files, ["/etc/modprobe.d/nobeep.conf"]);
        let gone = collected(&[Some(empty)], &[evil]);
        assert_eq!(gone, [(VAR.to_string(), "fine".to_string())]);
        // /etc/runyard is never collected
        let mut etc = m(&[], &[], &[]);
        etc.places.insert(ETC.into(), vec!["tokens".into()]);
        assert!(collected(&[Some(m(&[], &[], &[]))], &[etc]).is_empty());
    }

    #[test]
    fn a_name_goes_only_when_no_kept_release_uses_it() {
        let a = m(&[], &[], &["old-state", "shared"]);
        let b = m(&[], &[], &["shared", "new-state"]);
        // a is pruned, b is kept: only what a alone used goes
        assert_eq!(
            collected(&[Some(b.clone())], std::slice::from_ref(&a)),
            [(VAR.to_string(), "old-state".to_string())]
        );
        // a kept release without a manifest: what it needs is not known, nothing goes
        assert!(collected(&[Some(b), None], &[a]).is_empty());
    }

    #[test]
    fn a_switch_turns_off_and_removes_a_unit_and_a_file_on_disk() {
        let root = std::env::temp_dir().join(format!("runyard-manifest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut p = Paths::get();
        p.systemd_dir = root.join("systemd");
        p.usr_bin = root.join("bin/runyard");
        fs::create_dir_all(&p.systemd_dir).unwrap_or_default();
        fs::create_dir_all(root.join("bin")).unwrap_or_default();
        fs::write(p.systemd_dir.join("runyard-a.timer"), "x").unwrap_or_default();
        fs::write(p.systemd_dir.join("runyard-b.service"), "x").unwrap_or_default();
        fs::write(&p.usr_bin, "x").unwrap_or_default();
        let old = m(
            &["runyard-a.timer", "runyard-b.service"],
            &["/usr/local/bin/runyard"],
            &[],
        );
        let new = m(&["runyard-b.service"], &[], &[]);
        let said = retire(&p, &old, &new);
        assert!(!p.systemd_dir.join("runyard-a.timer").exists());
        assert!(p.systemd_dir.join("runyard-b.service").exists());
        assert!(!p.usr_bin.exists());
        assert_eq!(said.len(), 2, "{said:?}");
        // again: nothing left to do, nothing said
        assert!(retire(&p, &old, &new).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_an_older_version_kept_goes_unless_a_kept_release_lists_it() {
        let root = std::env::temp_dir().join(format!("runyard-retired-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut p = Paths::get();
        p.var_lib = root.join("var");
        let old = p.var_lib.join("token-expiry");
        fs::create_dir_all(&old).unwrap_or_default();
        fs::write(old.join("example"), "x").unwrap_or_default();
        // a kept release without a manifest: what it uses is not known, nothing goes
        assert!(remove_retired(&p, &[Some(m(&[], &[], &[])), None]).is_empty());
        assert!(old.exists());
        // a kept release still lists it: it stays
        assert!(remove_retired(&p, &[Some(m(&[], &[], &["token-expiry"]))]).is_empty());
        assert!(old.exists());
        // no kept release lists it: it goes, and is said
        let said = remove_retired(&p, &[Some(m(&[], &[], &["series"]))]);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(!old.exists());
        assert!(remove_retired(&p, &[Some(m(&[], &[], &[]))]).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
