//! `runyard update` on your own machine: bring the lab-runners checkout and the lab-runner
//! command up to date, report a newer actions/runner than host/runner.lock pins, and with --all
//! update every host of the declaration file (or, without one, of inventory/hosts.md) as well.

use crate::ui::Style;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The commit this binary was built from (empty if unknown; see build.rs).
pub const BUILT_FROM: &str = env!("LAB_RUNNER_COMMIT");

pub struct Local {
    pub repo_dir: Option<PathBuf>,
}

/// --repo-dir, then $LAB_RUNNERS_DIR, then ~/lab-runners.
/// The checkout runyard is built from: --repo-dir, $RUNYARD_DIR, $LAB_RUNNERS_DIR, else the first
/// of ~/runyard and ~/lab-runners that is a checkout (~/runyard if neither is).
pub fn repo_dir(given: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(d) = given {
        return Ok(d.to_path_buf());
    }
    for var in ["RUNYARD_DIR", "LAB_RUNNERS_DIR"] {
        if let Some(d) = std::env::var_os(var).filter(|d| !d.is_empty()) {
            return Ok(PathBuf::from(d));
        }
    }
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set; pass --repo-dir")?);
    Ok(["runyard", "lab-runners"]
        .iter()
        .map(|n| home.join(n))
        .find(|d| d.join(".git").exists())
        .unwrap_or_else(|| home.join("runyard")))
}

/// The URL the checkout was cloned from (its origin): where the hosts get runyard from.
pub fn origin_url(dir: &Path) -> Option<String> {
    git(dir, &["config", "--get", "remote.origin.url"])
        .ok()
        .filter(|u| !u.is_empty())
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(format!(
            "git {} in {} failed: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

fn short(c: &str) -> &str {
    &c[..c.len().min(7)]
}

/// Set in the environment when `update --all` has re-run itself with the newly built command.
pub const REEXEC_ENV: &str = "LAB_RUNNER_UPDATE_REEXEC";

/// Update the checkout and the installed command. Returns the exit code, the checkout directory,
/// and whether a new command was installed (this process still runs the old one).
pub fn local(o: &Local, st: Style) -> Result<(i32, PathBuf, bool), String> {
    let dir = repo_dir(o.repo_dir.as_deref())?;
    if !dir.join(".git").exists() {
        return Err(format!(
            "no runyard checkout at {}; clone runyard there (git clone <its git URL> {}) or pass --repo-dir. \
             On a runner host, run update from your own machine instead: runyard update --host <name>",
            dir.display(),
            dir.display()
        ));
    }
    let host = Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this machine".into());
    st.header(&host, "update");

    let old = git(&dir, &["rev-parse", "HEAD"])?;
    git(&dir, &["pull", "-q", "--ff-only"])?;
    let new = git(&dir, &["rev-parse", "HEAD"])?;
    let subject = git(&dir, &["log", "-1", "--format=%s"])?;
    if old == new {
        st.ok(&format!("lab-runners already at {} {subject}", short(&new)));
    } else {
        st.ok(&format!(
            "checkout updated {} -> {} {subject}",
            short(&old),
            short(&new)
        ));
    }

    let mut code = 0;
    let mut rebuilt = false;
    let version = env!("CARGO_PKG_VERSION");
    if BUILT_FROM == new {
        st.ok(&format!("runyard {version} is built from this commit"));
    } else if std::env::var_os(REEXEC_ENV).is_some() {
        st.warn(&format!(
            "this runyard was built from {}, not {}: the command just installed is not the one that runs (check: which lab-runner)",
            if BUILT_FROM.is_empty() { "an unknown commit" } else { short(BUILT_FROM) },
            short(&new)
        ));
    } else {
        // The top directory (runyard 0.8.0 and later); --force takes the commands over from the
        // package installed under the old name (lab-runner, from cli/).
        let top = dir.join("Cargo.toml").exists();
        let cli = if top { dir.clone() } else { dir.join("cli") };
        let has_cargo = Command::new("cargo")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if has_cargo {
            let mut c = Command::new("cargo");
            c.args(["install", "--locked", "--quiet"]);
            if top {
                c.arg("--force");
            }
            let s = c
                .arg("--path")
                .arg(&cli)
                .status()
                .map_err(|e| format!("cannot run cargo: {e}"))?;
            if s.success() {
                rebuilt = true;
                st.ok(&format!(
                    "runyard rebuilt from {} and installed (cargo install)",
                    short(&new)
                ));
            } else {
                st.fail(&format!(
                    "cargo install --locked --path {} failed; see above",
                    cli.display()
                ));
                code = 1;
            }
        } else {
            st.warn(&format!(
                "runyard was built from {}, the checkout is at {}; cargo was not found, so rebuild it yourself: \
                 cargo install --locked --path {}",
                if BUILT_FROM.is_empty() { "an unknown commit" } else { short(BUILT_FROM) },
                short(&new),
                cli.display()
            ));
        }
    }
    runner_notice(&dir, st);
    Ok((code, dir, rebuilt))
}

/// Parse "2.339.0" or "v2.339.0".
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut it = s.trim().trim_start_matches('v').split('.');
    let v = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    it.next().is_none().then_some(v)
}

pub fn pinned_runner(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("host/runner.lock"))
        .ok()?
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("RUNNER_VERSION=")
                .map(|v| v.trim().to_string())
        })
}

/// Say whether actions/runner has a newer release than host/runner.lock pins.
fn runner_notice(dir: &Path, st: Style) {
    let Some(pinned) = pinned_runner(dir) else {
        st.warn("could not read RUNNER_VERSION from host/runner.lock");
        return;
    };
    let latest = Command::new("gh")
        .args([
            "api",
            "repos/actions/runner/releases/latest",
            "--jq",
            ".tag_name",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let Some(latest) = latest else {
        st.warn(&format!(
            "could not ask GitHub for the latest actions/runner (gh api failed); runner.lock pins {pinned}"
        ));
        return;
    };
    match (parse_version(&latest), parse_version(&pinned)) {
        (Some(l), Some(p)) if l > p => st.warn(&format!(
            "actions/runner {latest} is out; runner.lock pins {pinned}. Running runners update themselves; \
             new instances use the pinned version until host/runner.lock (version and SHA-256) is updated"
        )),
        (Some(_), Some(_)) => st.ok(&format!("actions/runner {pinned} is the latest release")),
        _ => st.warn(&format!(
            "could not compare actions/runner versions (latest '{latest}', runner.lock '{pinned}')"
        )),
    }
}

/// Installed hosts from inventory/hosts.md: table rows whose State does not start with "not installed".
pub fn inventory_hosts(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            let cells: Vec<&str> = l
                .strip_prefix('|')?
                .strip_suffix('|')?
                .split('|')
                .map(str::trim)
                .collect();
            let name = *cells.first()?;
            let state = *cells.last()?;
            let valid = name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name != "Host"
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
            (valid && cells.len() > 1 && !state.to_ascii_lowercase().starts_with("not installed"))
                .then(|| name.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v2.340.1"), Some((2, 340, 1)));
        assert_eq!(parse_version("2.339.0"), Some((2, 339, 0)));
        assert_eq!(parse_version("2.339"), None);
        assert!(parse_version("v2.340.0") > parse_version("2.339.9"));
    }

    #[test]
    fn inventory() {
        let t = "| Host | Role | State |\n|---|---|---|\n| host-a | runner | Ubuntu installed |\n\
                 | host-b | runner | not installed |\n| host-c | compute node | Not installed yet |\n";
        assert_eq!(inventory_hosts(t), vec!["host-a".to_string()]);
    }
}
