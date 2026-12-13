//! `cargo xtask release prepare [auto|patch|minor]` and `cargo xtask release next-dev`: the edits
//! of a release (AGENTS.md, "Releases"), made by the workflow .github/workflows/release-pr.yml.
//!
//! `prepare` sets the version in Cargo.toml and Cargo.lock, renames `[Unreleased]` in
//! CHANGELOG.md to the version and today's date, starts an empty `[Unreleased]`, and ends the
//! section with a link to its commits since the last release. `auto` makes a patch when `[Unreleased]` holds only fixes, else the next minor.
//! `next-dev` puts the version on the next minor's `-DEV` after a release. Each prints the version
//! it set as the last line of its output.

use std::fs;
use std::path::Path;
use std::process::Command;

use semver::{Prerelease, Version};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Auto,
    Patch,
    Minor,
}

impl Kind {
    pub fn parse(s: &str) -> Result<Kind, String> {
        match s {
            "auto" => Ok(Kind::Auto),
            "patch" => Ok(Kind::Patch),
            "minor" => Ok(Kind::Minor),
            _ => Err(format!(
                "release prepare: '{s}' is not auto, patch or minor"
            )),
        }
    }
}

const UNRELEASED: &str = "## [Unreleased]";
const REPO: &str = "yamanori99/runyard";

pub fn prepare(root: &Path, kind: Kind) -> Result<i32, String> {
    let toml_path = root.join("Cargo.toml");
    let lock_path = root.join("Cargo.lock");
    let log_path = root.join("CHANGELOG.md");
    let toml = read(&toml_path)?;
    let lock = read(&lock_path)?;
    let log = read(&log_path)?;
    let current = package_version(&toml)?;
    let last = last_release(root)?;
    let (_, body, _) = unreleased(&log)?;
    let version = release_version(&current, &last, body, kind)?;
    let date = today()?;
    write(&toml_path, &set_package_version(&toml, &version)?)?;
    write(&lock_path, &set_lock_version(&lock, &version)?)?;
    write(&log_path, &cut(&log, &version, &date, &last)?)?;
    eprintln!("release {version} (from {current}, last release {last})");
    println!("{version}");
    Ok(0)
}

pub fn next_dev(root: &Path) -> Result<i32, String> {
    let toml_path = root.join("Cargo.toml");
    let lock_path = root.join("Cargo.lock");
    let toml = read(&toml_path)?;
    let current = package_version(&toml)?;
    if !current.pre.is_empty() {
        return Err(format!("release next-dev: {current} is not a release"));
    }
    let next = dev_after(&current)?;
    write(&toml_path, &set_package_version(&toml, &next)?)?;
    write(&lock_path, &set_lock_version(&read(&lock_path)?, &next)?)?;
    println!("{next}");
    Ok(0)
}

fn read(p: &Path) -> Result<String, String> {
    fs::read_to_string(p).map_err(|e| format!("cannot read {}: {e}", p.display()))
}

fn write(p: &Path, s: &str) -> Result<(), String> {
    fs::write(p, s).map_err(|e| format!("cannot write {}: {e}", p.display()))
}

fn run(root: &Path, cmd: &str, args: &[&str]) -> Result<String, String> {
    let o = Command::new(cmd)
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {cmd}: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(format!(
            "{cmd} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

/// The version of the [package] of Cargo.toml: its first `version = "..."` line.
fn package_version(toml: &str) -> Result<Version, String> {
    let v = toml
        .lines()
        .find_map(|l| l.strip_prefix("version = \"")?.strip_suffix('"'))
        .ok_or("Cargo.toml has no version line")?;
    Version::parse(v).map_err(|e| format!("Cargo.toml: version {v}: {e}"))
}

fn set_package_version(toml: &str, v: &Version) -> Result<String, String> {
    let mut done = false;
    let out: Vec<String> = toml
        .lines()
        .map(|l| {
            if !done && l.starts_with("version = \"") {
                done = true;
                format!("version = \"{v}\"")
            } else {
                l.to_string()
            }
        })
        .collect();
    if done {
        Ok(out.join("\n") + "\n")
    } else {
        Err("Cargo.toml has no version line".into())
    }
}

/// Cargo.lock: the version line right after `name = "runyard"`.
fn set_lock_version(lock: &str, v: &Version) -> Result<String, String> {
    let mut next = false;
    let mut done = false;
    let out: Vec<String> = lock
        .lines()
        .map(|l| {
            let line = if next && l.starts_with("version = \"") {
                done = true;
                format!("version = \"{v}\"")
            } else {
                l.to_string()
            };
            next = l == "name = \"runyard\"";
            line
        })
        .collect();
    if done {
        Ok(out.join("\n") + "\n")
    } else {
        Err("Cargo.lock has no package runyard".into())
    }
}

/// The newest tag vX.Y.Z reachable from HEAD.
fn last_release(root: &Path) -> Result<Version, String> {
    let t = run(
        root,
        "git",
        &[
            "describe",
            "--tags",
            "--abbrev=0",
            "--match",
            "v[0-9]*.[0-9]*.[0-9]*",
        ],
    )?;
    let t = t.trim();
    Version::parse(t.trim_start_matches('v')).map_err(|e| format!("tag {t}: {e}"))
}

/// The text before `## [Unreleased]` with its line, the section's body, and the rest from the
/// next `## [`.
fn unreleased(log: &str) -> Result<(&str, &str, &str), String> {
    let at = log
        .find(&format!("{UNRELEASED}\n"))
        .ok_or("CHANGELOG.md has no '## [Unreleased]' line")?;
    let start = at + UNRELEASED.len() + 1;
    let rest = log.get(start..).unwrap_or_default();
    let end = rest.find("\n## [").map_or(log.len(), |i| start + i + 1);
    Ok((
        log.get(..start).unwrap_or_default(),
        log.get(start..end).unwrap_or_default(),
        log.get(end..).unwrap_or_default(),
    ))
}

/// The `### ` headings of a section that have at least one line under them.
fn headings(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut head: Option<&str> = None;
    for l in body.lines() {
        if let Some(h) = l.strip_prefix("### ") {
            head = Some(h.trim());
        } else if l.starts_with("- ")
            && let Some(h) = head
            && !out.iter().any(|x| x == h)
        {
            out.push(h.to_string());
        }
    }
    out
}

fn release_version(
    current: &Version,
    last: &Version,
    body: &str,
    kind: Kind,
) -> Result<Version, String> {
    let heads = headings(body);
    if heads.is_empty() {
        return Err("CHANGELOG.md: [Unreleased] lists no change; nothing to release".into());
    }
    let fixes_only = heads.iter().all(|h| h == "Fixed");
    let patch = match kind {
        Kind::Auto => fixes_only,
        Kind::Patch if fixes_only => true,
        Kind::Patch => {
            return Err(format!(
                "a patch holds only fixes, and [Unreleased] also has {}",
                heads
                    .iter()
                    .filter(|h| *h != "Fixed")
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Kind::Minor => false,
    };
    if patch {
        return Ok(Version::new(last.major, last.minor, last.patch + 1));
    }
    if current.pre.as_str() != "DEV" {
        return Err(format!(
            "Cargo.toml says {current}; a minor release is made from X.Y.0-DEV"
        ));
    }
    let v = Version::new(current.major, current.minor, current.patch);
    if v <= *last {
        return Err(format!("{v} is not after the last release {last}"));
    }
    Ok(v)
}

fn dev_after(v: &Version) -> Result<Version, String> {
    let mut next = Version::new(v.major, v.minor + 1, 0);
    next.pre = Prerelease::new("DEV").map_err(|e| e.to_string())?;
    Ok(next)
}

fn today() -> Result<String, String> {
    Ok(run(Path::new("."), "date", &["-u", "+%F"])?
        .trim()
        .to_string())
}

/// CHANGELOG.md with [Unreleased] renamed to the release, a link to its commits since the last
/// release at its end, and an empty [Unreleased] above it.
fn cut(log: &str, v: &Version, date: &str, last: &Version) -> Result<String, String> {
    let (head, body, rest) = unreleased(log)?;
    let mut out = format!(
        "{head}\n## [{v}] - {date}\n\n{}\n\n**Full Changelog**: https://github.com/{REPO}/compare/v{last}...v{v}\n",
        body.trim()
    );
    if !rest.is_empty() {
        out.push('\n');
        out.push_str(rest);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|_| Version::new(0, 0, 0))
    }

    const FIXES: &str = "\n### Fixed\n\n- a fix\n\n";
    const MIXED: &str = "\n### Added\n\n- a thing\n\n### Fixed\n\n- a fix\n\n";

    #[test]
    fn only_fixes_make_a_patch_of_the_last_release() {
        assert_eq!(
            release_version(&v("0.22.0-DEV"), &v("0.21.0"), FIXES, Kind::Auto),
            Ok(v("0.21.1"))
        );
        assert_eq!(
            release_version(&v("0.22.0-DEV"), &v("0.21.3"), FIXES, Kind::Patch),
            Ok(v("0.21.4"))
        );
    }

    #[test]
    fn anything_else_makes_the_next_minor() {
        assert_eq!(
            release_version(&v("0.22.0-DEV"), &v("0.21.1"), MIXED, Kind::Auto),
            Ok(v("0.22.0"))
        );
        assert_eq!(
            release_version(&v("0.22.0-DEV"), &v("0.21.1"), FIXES, Kind::Minor),
            Ok(v("0.22.0"))
        );
    }

    #[test]
    fn a_patch_with_features_or_an_empty_section_is_refused() {
        assert!(release_version(&v("0.22.0-DEV"), &v("0.21.0"), MIXED, Kind::Patch).is_err());
        assert!(
            release_version(
                &v("0.22.0-DEV"),
                &v("0.21.0"),
                "\n### Fixed\n\n",
                Kind::Auto
            )
            .is_err()
        );
        assert!(release_version(&v("0.22.0"), &v("0.21.0"), MIXED, Kind::Auto).is_err());
        assert!(release_version(&v("0.21.0-DEV"), &v("0.21.0"), MIXED, Kind::Auto).is_err());
    }

    #[test]
    fn the_next_dev_follows_a_minor_and_a_patch_alike() {
        assert_eq!(dev_after(&v("0.22.0")), Ok(v("0.23.0-DEV")));
        assert_eq!(dev_after(&v("0.21.1")), Ok(v("0.22.0-DEV")));
    }

    #[test]
    fn the_versions_change_in_cargo_files_only_where_they_belong() {
        let toml = "[package]\nname = \"runyard\"\nversion = \"0.22.0-DEV\"\n\n[dependencies]\nx = { version = \"1\" }\n";
        let got = set_package_version(toml, &v("0.22.0")).unwrap_or_default();
        assert_eq!(got, toml.replace("0.22.0-DEV", "0.22.0"));
        assert_eq!(package_version(&got), Ok(v("0.22.0")));
        let lock = "[[package]]\nname = \"rustix\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"runyard\"\nversion = \"0.22.0-DEV\"\n";
        assert_eq!(
            set_lock_version(lock, &v("0.22.0")),
            Ok(lock.replace("0.22.0-DEV", "0.22.0"))
        );
        assert!(set_lock_version("name = \"other\"\nversion = \"1\"\n", &v("1.0.0")).is_err());
    }

    #[test]
    fn the_changelog_moves_unreleased_under_the_release_with_a_link_to_its_commits() {
        let log = "# Changelog\n\nIntro.\n\n## [Unreleased]\n\n### Fixed\n\n- a fix\n\n## [0.21.0] - 2026-12-13\n\n- old\n";
        let got = cut(log, &v("0.21.1"), "2026-12-14", &v("0.21.0")).unwrap_or_default();
        assert_eq!(
            got,
            "# Changelog\n\nIntro.\n\n## [Unreleased]\n\n## [0.21.1] - 2026-12-14\n\n### Fixed\n\n- a fix\n\n**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.21.0...v0.21.1\n\n## [0.21.0] - 2026-12-13\n\n- old\n"
        );
    }

    #[test]
    fn the_last_section_can_be_unreleased() {
        let got = cut(
            "# C\n\n## [Unreleased]\n\n### Added\n\n- x\n",
            &v("0.2.0"),
            "2026-01-01",
            &v("0.1.0"),
        )
        .unwrap_or_default();
        assert_eq!(
            got,
            "# C\n\n## [Unreleased]\n\n## [0.2.0] - 2026-01-01\n\n### Added\n\n- x\n\n**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.1.0...v0.2.0\n"
        );
    }
}
