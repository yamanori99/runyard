//! Before a new version is put in place: what it changes on this host by itself, and what a
//! person has to change first (`runyard host check-upgrade`, and the first step of every update).
//!
//! A host follows the newest builds, breaking ones too (setting `follow`), and nobody keeps an
//! older version alive with fixes. So the new version takes the host over from the old one: it
//! moves state, units and settings to its own form by itself. What it cannot decide alone (a
//! setting whose value it would read differently, or not at all) stops the update before
//! anything changes: the host keeps the version it runs, and status, doctor and sync say what to
//! change. A thing the new version cannot classify counts as needing a person.
//!
//! This check lives in the new version, because only the new version knows what it changed. A
//! release that retires a setting whose value matters, or changes the meaning of one, adds the
//! case here.

use crate::sys;
use semver::Version;
use serde::{Deserialize, Serialize};

/// The oldest version whose host this version takes over: the minor release before it (X.(Y-1).0
/// for X.Y.Z). Older hosts are installed again (runners removed, the old installation deleted); no
/// older minor gets fixes. `cargo xtask release next-dev minor` raises it with the version, and a
/// test holds it there.
pub const OLDEST_FROM: (u64, u64, u64) = (0, 23, 0);

/// One thing that differs between the versions on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// What it is, where.
    pub what: String,
    /// What happens to it (auto), or what to change (human, unknown).
    pub change: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The version in use ("" when nothing is installed yet).
    pub from: String,
    pub to: String,
    /// Changed by the update itself.
    pub auto: Vec<Item>,
    /// To be changed by a person before the update.
    pub human: Vec<Item>,
    /// Not known to this version: counted as needing a person.
    pub unknown: Vec<Item>,
}

impl Report {
    /// May the update go on?
    pub fn clear(&self) -> bool {
        self.human.is_empty() && self.unknown.is_empty()
    }

    /// What blocks it, in one paragraph: "a; b".
    pub fn blockers(&self) -> String {
        self.human
            .iter()
            .chain(&self.unknown)
            .map(|i| format!("{}: {}", i.what, i.change))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// The version a program reports (`runyard 0.21.0-DEV.4 (abc1234, dev build)`).
pub fn version_of(says: &str) -> Option<Version> {
    Version::parse(says.trim().strip_prefix("runyard ")?.split(' ').next()?).ok()
}

/// What the update from `from` (None: nothing installed yet) to `to` does with the host's
/// settings file `conf` (its text, as in /etc/runyard/runyard.conf).
pub fn check(from: Option<&Version>, to: &Version, conf: &str) -> Report {
    let mut r = Report {
        from: from.map(Version::to_string).unwrap_or_default(),
        to: to.to_string(),
        ..Report::default()
    };
    let older = from.is_some_and(|f| f > to);
    if let Some(f) = from {
        let (a, b, c) = OLDEST_FROM;
        // the version without its pre-release part, as the sync on the Mac compares it
        // (`MIN_HOST_VERSION`): a development build of the oldest minor version is taken over
        if (f.major, f.minor, f.patch) < (a, b, c) {
            r.human.push(Item {
                what: format!("runyard {f} in use"),
                change: format!(
                    "{to} takes over hosts of {a}.{b}.{c} and later; remove its runners and the old installation, then install it again"
                ),
            });
        }
        if older {
            r.auto.push(Item {
                what: format!("runyard {f} in use, newer than {to}"),
                change: "going back: settings this version does not know are kept and ignored"
                    .into(),
            });
        }
    }
    let file = sys::CONF;
    for (n, line) in conf.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let at = format!("{file} line {}", n + 1);
        let Some((var, value)) = l.split_once('=') else {
            r.unknown.push(Item {
                what: format!("{at}: '{l}'"),
                change: "not a setting (NAME=value); delete the line".into(),
            });
            continue;
        };
        let (var, value) = (
            var.trim(),
            value.trim().trim_matches('"').trim_matches('\''),
        );
        if var == "RUNYARD_ROOT" {
            continue;
        }
        if let Some((name, new_var, since)) = crate::config::renamed(var) {
            let checked = crate::config::key(new_var).and_then(|k| crate::config::check(k, value));
            match checked {
                Ok(_) => r.auto.push(Item {
                    what: format!("{at}: {var}"),
                    change: format!("renamed to {name} ({new_var}) by the update, as in {since}"),
                }),
                Err(e) => r.human.push(Item {
                    what: format!("{at}: {var} = {value}"),
                    change: format!(
                        "{to} does not take it ({e}); set {name} in the declaration and run runyard sync"
                    ),
                }),
            }
            continue;
        }
        if let Some((name, _, why)) = crate::config::retired(var) {
            r.auto.push(Item {
                what: format!("{at}: {var} ({name})"),
                change: format!("removed by the update: {name} is {why}"),
            });
            continue;
        }
        match crate::config::key(var) {
            Ok(k) => {
                if let Err(e) = crate::config::check(k, value) {
                    r.human.push(Item {
                        what: format!("{at}: {} = {value}", k.name),
                        change: format!(
                            "{to} does not take it ({e}); set {} in the declaration and run runyard sync",
                            k.name
                        ),
                    });
                }
            }
            Err(_) if older => {}
            Err(_) => r.unknown.push(Item {
                what: format!("{at}: {var}"),
                change: format!(
                    "{to} has no such setting and cannot tell what it meant; delete the line (sudo runyard config list shows the settings)"
                ),
            }),
        }
    }
    r
}

/// The version of the release in use: Ok(None) when none is installed.
pub fn installed(p: &crate::host::Paths) -> Result<Option<Version>, String> {
    let prog = p.opt.join("current").join("bin").join("runyard");
    if !p.opt.join("current").exists() {
        return Ok(None);
    }
    let o = sys::capture(&prog.to_string_lossy(), &["--version"]);
    match version_of(&o.stdout) {
        Some(v) if o.ok => Ok(Some(v)),
        _ => Err(format!(
            "cannot tell the version in use ({} --version said '{}')",
            prog.display(),
            o.stdout.trim()
        )),
    }
}

/// This program's version, with a development build's number (0.21.0-DEV.42): 0.21.0-DEV alone
/// would count as older than every numbered build of it.
pub fn this_version() -> Version {
    version_of(&format!("runyard {}", env!("RUNYARD_VERSION_LONG")))
        .or_else(|| Version::parse(env!("CARGO_PKG_VERSION")).ok())
        .unwrap_or_else(|| Version::new(0, 0, 0))
}

/// The check against the host as it is: the release in use and /etc/runyard/runyard.conf. A
/// version in use that cannot be told counts as unknown.
pub fn check_host(p: &crate::host::Paths, from: Option<Version>) -> Report {
    let conf = std::fs::read_to_string(&p.conf).unwrap_or_default();
    let to = this_version();
    match from.map(|v| Ok(Some(v))).unwrap_or_else(|| installed(p)) {
        Ok(f) => check(f.as_ref(), &to, &conf),
        Err(e) => {
            let mut r = check(None, &to, &conf);
            r.unknown.push(Item {
                what: "the release in use".into(),
                change: e,
            });
            r
        }
    }
}

/// `runyard host check-upgrade [--from VERSION] [--json]`: exit 0 when the update may go on, 3
/// when a person has to change something first, 1 when it cannot be run.
pub fn main(from: Option<String>, json: bool) -> i32 {
    let p = crate::host::Paths::get();
    let from = match from
        .as_deref()
        .map(|f| Version::parse(f.trim_start_matches('v')))
    {
        None => None,
        Some(Ok(v)) => Some(v),
        Some(Err(e)) => {
            crate::out::error(&format!("runyard: --from: {e}"));
            return 1;
        }
    };
    let r = check_host(&p, from);
    if json {
        match serde_json::to_string(&r) {
            Ok(s) => crate::host::say(&s),
            Err(e) => {
                crate::out::error(&format!("runyard: {e}"));
                return 1;
            }
        }
    } else {
        let from = if r.from.is_empty() {
            "nothing installed".to_string()
        } else {
            r.from.clone()
        };
        crate::host::say(&format!("from {from} to {}", r.to));
        for (head, items) in [
            ("changed by the update", &r.auto),
            ("to change first", &r.human),
            ("not known to this version (change first)", &r.unknown),
        ] {
            for i in items {
                crate::host::say(&format!("  {head}: {}: {}", i.what, i.change));
            }
        }
        if r.clear() {
            crate::host::say("✓ the update may go on");
        } else {
            crate::host::say(
                "✗ the update would stop before changing anything; change the above first",
            );
        }
    }
    if r.clear() { 0 } else { 3 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|_| Version::new(0, 0, 0))
    }

    /// The oldest version taken over (OLDEST_FROM), so the tests follow it when it is raised
    /// at the start of each minor.
    fn oldest() -> Version {
        let (a, b, c) = OLDEST_FROM;
        Version::new(a, b, c)
    }

    /// The minor release after the oldest taken over: the version a host updates to.
    fn next() -> Version {
        let (a, b, _) = OLDEST_FROM;
        Version::new(a, b + 1, 0)
    }

    /// A release of the minor before the oldest taken over.
    fn too_old() -> Version {
        let (a, b, _) = OLDEST_FROM;
        Version::new(a, b.saturating_sub(1), 0)
    }

    #[test]
    fn known_valid_settings_need_nothing() {
        let r = check(
            Some(&oldest()),
            &next(),
            "# comment\n\nRUNYARD_ROOT=/opt/runyard\nRUNYARD_MAX_CONCURRENT_JOBS=4\nRUNYARD_CHANNEL=dev\n",
        );
        assert!(r.clear(), "{r:?}");
        assert!(r.auto.is_empty());
    }

    #[test]
    fn a_retired_setting_is_removed_by_the_update() {
        let r = check(Some(&oldest()), &next(), "RUNYARD_SLOT_WAIT_SECONDS=60\n");
        assert!(r.clear());
        assert!(
            r.auto
                .iter()
                .any(|i| i.what.contains("line 1") && i.change.contains("removed")),
            "{r:?}"
        );
    }

    #[test]
    fn a_renamed_setting_is_renamed_by_the_update() {
        let r = check(Some(&oldest()), &next(), "RUNYARD_FOLLOW=dev\n");
        assert!(r.clear(), "{r:?}");
        assert!(
            r.auto
                .iter()
                .any(|i| i.what.contains("RUNYARD_FOLLOW")
                    && i.change.contains("renamed to channel")),
            "{r:?}"
        );
        // with a value the new name does not take, a person changes it first
        let r = check(Some(&oldest()), &next(), "RUNYARD_FOLLOW=nightly\n");
        assert!(!r.clear(), "{r:?}");
    }

    #[test]
    fn a_value_the_new_version_does_not_take_needs_a_person() {
        let r = check(Some(&oldest()), &next(), "RUNYARD_CHANNEL=nightly\n");
        assert!(!r.clear());
        let b = r.blockers();
        assert!(
            b.contains("line 1: channel = nightly") && b.contains("run runyard sync"),
            "{b}"
        );
    }

    #[test]
    fn what_this_version_cannot_classify_blocks_the_update() {
        let r = check(Some(&oldest()), &next(), "RUNYARD_SOMETHING=1\nnonsense\n");
        assert!(!r.clear());
        assert_eq!(r.unknown.len(), 2, "{r:?}");
        assert!(r.unknown[0].what.contains("RUNYARD_SOMETHING"));
    }

    #[test]
    fn the_oldest_version_taken_over_is_the_minor_release_before_this_one() {
        let me = v(env!("CARGO_PKG_VERSION"));
        // X.0.Z: the release before is decided by hand (no minor to step back from)
        if me.minor > 0 {
            assert_eq!(
                OLDEST_FROM,
                (me.major, me.minor - 1, 0),
                "{me} takes over hosts from its minor release before (cargo xtask release next-dev minor sets it)"
            );
        }
    }

    #[test]
    fn a_development_build_of_the_oldest_version_taken_over_is_taken_over() {
        let (a, b, c) = OLDEST_FROM;
        let dev = v(&format!("{a}.{b}.{c}-DEV.63"));
        let r = check(Some(&dev), &next(), "");
        assert!(r.clear(), "{r:?}");
        let before = v(&format!("{a}.{}.9-DEV.1", b.saturating_sub(1)));
        assert!(!check(Some(&before), &next(), "").clear());
    }

    #[test]
    fn a_host_too_old_to_take_over_needs_a_person() {
        let r = check(Some(&too_old()), &next(), "");
        assert!(!r.clear());
        assert!(r.blockers().contains("install it again"));
        assert!(check(Some(&oldest()), &next(), "").clear());
        // nothing installed yet: nothing to take over
        assert!(check(None, &next(), "").clear());
    }

    #[test]
    fn going_back_keeps_settings_the_older_version_does_not_know() {
        let r = check(Some(&next()), &oldest(), "RUNYARD_SOMETHING=1\n");
        assert!(r.clear(), "{r:?}");
        assert!(r.auto.iter().any(|i| i.change.contains("going back")));
    }

    #[test]
    fn a_later_development_build_is_not_going_back() {
        let r = check(Some(&v("0.21.0-DEV.74")), &v("0.21.0-DEV.79"), "");
        assert!(
            r.auto.iter().all(|i| !i.change.contains("going back")),
            "{r:?}"
        );
        // this program counts by its build's number, as `runyard --version` says it
        let says = format!("runyard {}", env!("RUNYARD_VERSION_LONG"));
        assert_eq!(Some(this_version()), version_of(&says));
    }

    #[test]
    fn a_development_build_is_read_by_its_version() {
        assert_eq!(
            version_of("runyard 0.21.0-DEV.4 (abc1234, dev build)"),
            Some(v("0.21.0-DEV.4"))
        );
        assert_eq!(version_of("runyard 0.21.0 (abc1234)"), Some(v("0.21.0")));
        assert_eq!(version_of("garbage"), None);
    }

    #[test]
    fn the_report_survives_json() {
        let r = check(Some(&oldest()), &next(), "RUNYARD_X=1\n");
        let s = serde_json::to_string(&r).unwrap_or_default();
        let back: Report = serde_json::from_str(&s).unwrap_or_default();
        assert_eq!(back, r);
    }
}
