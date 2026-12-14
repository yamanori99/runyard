//! `cargo xtask release prepare`, `release next-dev [minor|patch]` and `release backport SHA`:
//! the edits of a release (AGENTS.md, "Releases"), made by .github/workflows/release-pr.yml and
//! backport.yml.
//!
//! `prepare` releases what Cargo.toml's version leads to: from `X.Y.0-DEV` (main) the minor
//! release X.Y.0, from `X.Y.Z-DEV` with Z above 0 (the branch release-X.Y) the patch X.Y.Z, which
//! holds only fixes. It sets the version in Cargo.toml and Cargo.lock, renames `[Unreleased]` in
//! CHANGELOG.md to the version and today's date, starts an empty `[Unreleased]`, and ends the
//! section with a link to its commits since the last release.
//! `next-dev minor` puts main on the next minor's `-DEV` after a release, and raises the oldest
//! release it takes over (`OLDEST_FROM`) to the release just made; `next-dev patch` puts the
//! branch release-X.Y on the next patch's (`0.22.1-DEV` after 0.22.0).
//! `backport SHA` adds the CHANGELOG lines a commit of main added under Fixed to this checkout's
//! `[Unreleased]` (a cherry-pick of the rest conflicts there).
//! Each prints the version it set (or the lines it added) as the last line of its output.

use std::fs;
use std::path::Path;
use std::process::Command;

use semver::{Prerelease, Version};

const UNRELEASED: &str = "## [Unreleased]";
const REPO: &str = "yamanori99/runyard";

pub fn prepare(root: &Path) -> Result<i32, String> {
    let toml_path = root.join("Cargo.toml");
    let lock_path = root.join("Cargo.lock");
    let log_path = root.join("CHANGELOG.md");
    let toml = read(&toml_path)?;
    let lock = read(&lock_path)?;
    let log = read(&log_path)?;
    let current = package_version(&toml)?;
    let last = last_release(root)?;
    let (_, body, _) = unreleased(&log)?;
    let version = release_version(&current, &last, body)?;
    let date = today()?;
    write(&toml_path, &set_package_version(&toml, &version)?)?;
    write(&lock_path, &set_lock_version(&lock, &version)?)?;
    write(&log_path, &cut(&log, &version, &date, &last)?)?;
    eprintln!("release {version} (from {current}, last release {last})");
    println!("{version}");
    Ok(0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Next {
    /// main, after a release: the next minor's -DEV
    Minor,
    /// release-X.Y, after X.Y.Z: X.Y.(Z+1)-DEV
    Patch,
}

impl Next {
    pub fn parse(s: &str) -> Result<Next, String> {
        match s {
            "minor" => Ok(Next::Minor),
            "patch" => Ok(Next::Patch),
            _ => Err(format!("release next-dev: '{s}' is not minor or patch")),
        }
    }
}

pub fn next_dev(root: &Path, which: Next) -> Result<i32, String> {
    let toml_path = root.join("Cargo.toml");
    let lock_path = root.join("Cargo.lock");
    let toml = read(&toml_path)?;
    let current = package_version(&toml)?;
    if !current.pre.is_empty() {
        return Err(format!("release next-dev: {current} is not a release"));
    }
    let next = dev_after(&current, which)?;
    write(&toml_path, &set_package_version(&toml, &next)?)?;
    write(&lock_path, &set_lock_version(&read(&lock_path)?, &next)?)?;
    if which == Next::Minor {
        let up = root.join(UPGRADE_RS);
        let from = Version::new(current.major, current.minor, 0);
        write(&up, &set_oldest_from(&read(&up)?, &from)?)?;
    }
    println!("{next}");
    Ok(0)
}

/// `dir`: the checkout of the release branch (the cherry-pick's), which may be another than this
/// program's (the workflow builds xtask from main, which knows how).
pub fn backport(root: &Path, sha: &str) -> Result<i32, String> {
    let before = run(root, "git", &["show", &format!("{sha}^:CHANGELOG.md")])?;
    let after = run(root, "git", &["show", &format!("{sha}:CHANGELOG.md")])?;
    let lines = fixed_lines_added(&before, &after)?;
    let log_path = root.join("CHANGELOG.md");
    write(&log_path, &add_fixed(&read(&log_path)?, &lines)?)?;
    println!("{}", lines.join(" | "));
    Ok(0)
}

/// The lines a commit added to [Unreleased], which must all be under Fixed: a backport carries
/// fixes only (a line under Known issues is left out: the release branch lists its own).
fn fixed_lines_added(before: &str, after: &str) -> Result<Vec<String>, String> {
    let (_, old, _) = unreleased(before)?;
    let (_, new, _) = unreleased(after)?;
    let mut head = "";
    let mut out = vec![];
    for l in new.lines() {
        if let Some(h) = l.strip_prefix("### ") {
            head = h.trim();
        } else if l.starts_with("- ") && head != KNOWN_ISSUES && !old.lines().any(|o| o == l) {
            if head != "Fixed" {
                return Err(format!(
                    "the commit adds a line under {head}, not Fixed; only fixes are backported: {l}"
                ));
            }
            out.push(l.to_string());
        }
    }
    if out.is_empty() {
        return Err("the commit adds no line under Fixed in [Unreleased] of CHANGELOG.md".into());
    }
    Ok(out)
}

/// CHANGELOG.md with `lines` at the end of [Unreleased]'s Fixed (which is made if missing).
fn add_fixed(log: &str, lines: &[String]) -> Result<String, String> {
    let (head, body, rest) = unreleased(log)?;
    let mut body = body.trim_end().to_string();
    if !body.lines().any(|l| l.trim() == "### Fixed") {
        body.push_str("\n\n### Fixed\n");
    }
    // the Fixed section's end: the next ### heading after it, or the end of [Unreleased]
    let at = body.find("### Fixed").unwrap_or(0);
    let end = body
        .get(at + 1..)
        .and_then(|r| r.find("\n### "))
        .map_or(body.len(), |i| at + 1 + i);
    let (a, b) = body.split_at(end);
    let mut fixed = a.trim_end().to_string();
    if fixed.ends_with("### Fixed") {
        fixed.push('\n');
    }
    for l in lines {
        fixed.push('\n');
        fixed.push_str(l);
    }
    let body = format!(
        "{fixed}{}",
        if b.is_empty() {
            String::new()
        } else {
            format!("\n{b}")
        }
    );
    let mut out = format!("{head}\n{}\n", body.trim());
    if !rest.is_empty() {
        out.push('\n');
        out.push_str(rest);
    }
    Ok(out)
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

/// Not a change: what is known to go wrong, carried from release to release.
const KNOWN_ISSUES: &str = "Known issues";

/// The `### ` headings of a section that have at least one line under them (Known issues aside:
/// it is no change).
fn headings(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut head: Option<&str> = None;
    for l in body.lines() {
        if let Some(h) = l.strip_prefix("### ") {
            head = Some(h.trim());
        } else if l.starts_with("- ")
            && let Some(h) = head
            && h != KNOWN_ISSUES
            && !out.iter().any(|x| x == h)
        {
            out.push(h.to_string());
        }
    }
    out
}

/// The release that Cargo.toml's `X.Y.Z-DEV` leads to: X.Y.0 (a minor, from main) or, with Z
/// above 0, the patch X.Y.Z (from release-X.Y), which holds only fixes.
fn release_version(current: &Version, last: &Version, body: &str) -> Result<Version, String> {
    let heads = headings(body);
    if heads.is_empty() {
        return Err("CHANGELOG.md: [Unreleased] lists no change; nothing to release".into());
    }
    if current.pre.as_str() != "DEV" {
        return Err(format!(
            "Cargo.toml says {current}; a release is made from X.Y.Z-DEV"
        ));
    }
    let v = Version::new(current.major, current.minor, current.patch);
    if v.patch > 0
        && let Some(h) = heads.iter().find(|h| *h != "Fixed")
    {
        return Err(format!(
            "{v} is a patch, which holds only fixes, and [Unreleased] also has {h}"
        ));
    }
    if v <= *last {
        return Err(format!("{v} is not after the last release {last}"));
    }
    Ok(v)
}

fn dev_after(v: &Version, which: Next) -> Result<Version, String> {
    let mut next = match which {
        Next::Minor => Version::new(v.major, v.minor + 1, 0),
        Next::Patch => Version::new(v.major, v.minor, v.patch + 1),
    };
    next.pre = Prerelease::new("DEV").map_err(|e| e.to_string())?;
    Ok(next)
}

/// Where the oldest release a version takes over is declared.
const UPGRADE_RS: &str = "src/host/update/upgrade.rs";

/// upgrade.rs with `OLDEST_FROM` set to `v`: the next minor takes over hosts from the release
/// just made, and no older ones.
fn set_oldest_from(text: &str, v: &Version) -> Result<String, String> {
    const HEAD: &str = "pub const OLDEST_FROM: (u64, u64, u64) = ";
    let mut found = false;
    let mut out: Vec<String> = vec![];
    for l in text.lines() {
        if l.starts_with(HEAD) {
            found = true;
            out.push(format!("{HEAD}({}, {}, {});", v.major, v.minor, v.patch));
        } else {
            out.push(l.to_string());
        }
    }
    if !found {
        return Err(format!("{UPGRADE_RS}: no line starts with '{HEAD}'"));
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    Ok(s)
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
    fn the_next_minor_takes_over_hosts_from_the_release_just_made() {
        let text = "/// doc\npub const OLDEST_FROM: (u64, u64, u64) = (0, 21, 0);\n\nfn f() {}\n";
        let new = set_oldest_from(text, &Version::new(0, 22, 0)).unwrap();
        assert_eq!(
            new,
            "/// doc\npub const OLDEST_FROM: (u64, u64, u64) = (0, 22, 0);\n\nfn f() {}\n"
        );
        assert!(set_oldest_from("fn f() {}\n", &Version::new(0, 22, 0)).is_err());
        // the line it rewrites is there
        let real = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join(UPGRADE_RS),
        )
        .unwrap();
        assert!(set_oldest_from(&real, &Version::new(0, 22, 0)).is_ok());
    }

    #[test]
    fn main_makes_the_minor_and_a_release_branch_the_patch() {
        assert_eq!(
            release_version(&v("0.22.0-DEV"), &v("0.21.1"), MIXED),
            Ok(v("0.22.0"))
        );
        assert_eq!(
            release_version(&v("0.22.0-DEV"), &v("0.21.1"), FIXES),
            Ok(v("0.22.0"))
        );
        assert_eq!(
            release_version(&v("0.21.2-DEV"), &v("0.21.1"), FIXES),
            Ok(v("0.21.2"))
        );
    }

    #[test]
    fn a_patch_with_features_or_an_empty_section_is_refused() {
        assert!(release_version(&v("0.21.2-DEV"), &v("0.21.1"), MIXED).is_err());
        assert!(release_version(&v("0.22.0-DEV"), &v("0.21.0"), "\n### Fixed\n\n").is_err());
        assert!(release_version(&v("0.22.0"), &v("0.21.0"), MIXED).is_err());
        assert!(release_version(&v("0.21.0-DEV"), &v("0.21.0"), MIXED).is_err());
    }

    #[test]
    fn known_issues_are_no_change() {
        let known = "\n### Known issues\n\n- a known issue\n\n";
        let fixes_and_known = format!("{FIXES}{known}");
        assert_eq!(
            release_version(&v("0.21.2-DEV"), &v("0.21.1"), &fixes_and_known),
            Ok(v("0.21.2"))
        );
        assert!(release_version(&v("0.22.0-DEV"), &v("0.21.0"), known).is_err());
        // a fix that also lists a known issue is backported as its fix
        let before = "# C\n\n## [Unreleased]\n\n### Fixed\n\n- old fix\n\n### Known issues\n\n## [0.22.0] - 2026-12-20\n";
        let after = before
            .replace("- old fix\n", "- old fix\n- new fix\n")
            .replace(
                "### Known issues\n",
                "### Known issues\n\n- a known issue\n",
            );
        assert_eq!(
            fixed_lines_added(before, &after),
            Ok(vec!["- new fix".to_string()])
        );
    }

    #[test]
    fn after_a_release_main_goes_to_the_next_minor_and_the_branch_to_the_next_patch() {
        assert_eq!(dev_after(&v("0.22.0"), Next::Minor), Ok(v("0.23.0-DEV")));
        assert_eq!(dev_after(&v("0.22.0"), Next::Patch), Ok(v("0.22.1-DEV")));
        assert_eq!(dev_after(&v("0.21.1"), Next::Patch), Ok(v("0.21.2-DEV")));
    }

    #[test]
    fn a_backport_carries_the_fixed_lines_of_its_commit() {
        let before = "# C\n\n## [Unreleased]\n\n### Added\n\n- a feature\n\n### Fixed\n\n- old fix\n\n## [0.22.0] - 2026-12-20\n";
        let after = before.replace("- old fix\n", "- old fix\n- new fix\n");
        assert_eq!(
            fixed_lines_added(before, &after),
            Ok(vec!["- new fix".to_string()])
        );
        let feature = before.replace("- a feature\n", "- a feature\n- another\n");
        assert!(fixed_lines_added(before, &feature).is_err());
        assert!(fixed_lines_added(before, before).is_err());
        // into the branch's [Unreleased], with or without a Fixed section there
        let branch = "# C\n\n## [Unreleased]\n\n## [0.22.0] - 2026-12-20\n\n- x\n";
        assert_eq!(
            add_fixed(branch, &["- new fix".to_string()]),
            Ok("# C\n\n## [Unreleased]\n\n### Fixed\n\n- new fix\n\n## [0.22.0] - 2026-12-20\n\n- x\n".to_string())
        );
        let has = "# C\n\n## [Unreleased]\n\n### Fixed\n\n- one\n\n## [0.22.0] - 2026-12-20\n";
        assert_eq!(
            add_fixed(has, &["- two".to_string()]),
            Ok(
                "# C\n\n## [Unreleased]\n\n### Fixed\n\n- one\n- two\n\n## [0.22.0] - 2026-12-20\n"
                    .to_string()
            )
        );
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
