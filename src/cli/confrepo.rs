//! Before `sync` reads the declaration, it makes sure the declaration is the one everybody shares:
//! the configuration repository is fetched, and sync stops, saying why, when the checkout is
//! behind its origin, has changes that are not committed, follows a branch other than origin's
//! default branch, or when another branch of origin changes the declaration in a way the default
//! branch does not have. A host must not be made to match a declaration that is out of date or
//! that only one machine has.
//!
//! runyard reads the repository and fetches it. When the checkout is only behind (on origin's
//! default branch, which it follows, with nothing of its own: no commit and no change), sync
//! brings it forward (a fast-forward, which loses nothing) and says so; it never merges, commits
//! or pushes. What to do about a stop is left to the person, and the message says how.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What sync learned about the checkout that holds the declaration.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Facts {
    /// The branch checked out (None: a detached HEAD).
    pub branch: Option<String>,
    /// The branch it follows, as origin/<name> (None: it follows none).
    pub upstream: Option<String>,
    /// origin's default branch, as origin/<name> (None: not known).
    pub default: Option<String>,
    /// Files with changes that are not committed (tracked files), and the declaration itself
    /// when git does not track it.
    pub dirty: Vec<String>,
    /// Commits of origin's default branch that the checkout does not have.
    pub behind: u32,
    /// Commits of the checkout that origin's default branch does not have.
    pub ahead: u32,
    /// Branches of origin with commits that change the declaration and are not on the default
    /// branch: (origin/<name>, how many).
    pub elsewhere: Vec<(String, u32)>,
    /// The fetch failed: why (the checks then use what was fetched before).
    pub fetch_failed: Option<String>,
}

impl Facts {
    /// Only behind: on origin's default branch, which it follows, fetched, with nothing of its
    /// own and nothing elsewhere. Then a fast-forward brings it up to date and loses nothing.
    pub fn only_behind(&self) -> bool {
        self.behind > 0
            && self.ahead == 0
            && self.dirty.is_empty()
            && self.elsewhere.is_empty()
            && self.fetch_failed.is_none()
            && self.branch.is_some()
            && self.default.is_some()
            && self.upstream == self.default
    }
}

/// Bring the checkout that holds `file` forward to `to` (origin/<default>), fast-forward only.
/// What it did ("3 commits of origin/main: abc1234..def5678"), or why not.
pub fn fast_forward(file: &Path, to: &str) -> Result<String, String> {
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let dir = file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let top =
        PathBuf::from(git(&dir, &["rev-parse", "--show-toplevel"]).ok_or("not a git checkout")?);
    let before = git(&top, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let n = count(&top, &format!("HEAD..{to}"), None);
    let o = Command::new("git")
        .arg("-C")
        .arg(&top)
        .args(["merge", "--ff-only", "--quiet", to])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !o.status.success() {
        let e = String::from_utf8_lossy(&o.stderr);
        return Err(e
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("git merge --ff-only failed")
            .trim()
            .to_string());
    }
    let after = git(&top, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    Ok(format!(
        "{} of {to}: {before}..{after}",
        if n == 1 {
            "1 commit".to_string()
        } else {
            format!("{n} commits")
        }
    ))
}

/// Why sync stops (empty: it may go on), and what it only notes.
pub fn verdict(f: &Facts) -> (Vec<String>, Vec<String>) {
    let mut stop = vec![];
    let mut note = vec![];
    if let Some(e) = &f.fetch_failed {
        stop.push(format!(
            "could not fetch the configuration repository from origin ({e}), so it is not known whether the declaration is up to date; try again when origin can be reached (--no-fetch goes on with what was fetched before)"
        ));
    }
    let default = f.default.as_deref();
    match (&f.branch, default) {
        (None, _) => stop.push(
            "the configuration repository is not on a branch (detached HEAD); check out origin's default branch".into(),
        ),
        (Some(_), None) => stop.push(
            "origin's default branch is not known; run git remote set-head origin --auto in the configuration repository".into(),
        ),
        (Some(b), Some(d)) => {
            if f.upstream.as_deref() != Some(d) {
                let follows = match &f.upstream {
                    Some(u) => format!("follows {u}"),
                    None => "follows no branch of origin".into(),
                };
                stop.push(format!(
                    "the configuration repository is on {b}, which {follows}; the declaration the hosts follow is on origin's default branch, {d}. Check out that branch (git switch {})",
                    d.trim_start_matches("origin/")
                ));
            }
        }
    }
    if !f.dirty.is_empty() {
        stop.push(format!(
            "the configuration repository has changes that are not committed ({}); commit and push them first, or put them aside (git stash)",
            f.dirty.join(", ")
        ));
    }
    if f.behind > 0
        && let Some(d) = default
    {
        stop.push(format!(
            "the configuration repository is {} commit(s) behind {d}; bring it up to date first (git pull --ff-only)",
            f.behind
        ));
    }
    for (b, n) in &f.elsewhere {
        stop.push(format!(
            "{b} has {n} commit(s) that change the declaration and are not on {}; merge them into it, or delete the branch if they are not wanted",
            default.unwrap_or("the default branch")
        ));
    }
    if f.ahead > 0 && stop.is_empty() {
        note.push(format!(
            "{} commit(s) of the configuration repository are not pushed yet: other machines do not have them (git push)",
            f.ahead
        ));
    }
    (stop, note)
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn count(dir: &Path, range: &str, path: Option<&str>) -> u32 {
    let mut a = vec!["rev-list", "--count", range];
    if let Some(p) = path {
        a.extend(["--", p]);
    }
    git(dir, &a).and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// The checkout that holds `file`, fetched (unless `fetch` is false) and looked at. None: the
/// file is not in a git repository with a remote named origin, and nothing is checked.
pub fn look(file: &Path, fetch: bool) -> Option<Facts> {
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let dir = file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let top = PathBuf::from(git(&dir, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["remote", "get-url", "origin"])?;
    let rel = file
        .strip_prefix(std::fs::canonicalize(&top).unwrap_or(top.clone()))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut f = Facts::default();
    if fetch {
        let o = Command::new("git")
            .arg("-C")
            .arg(&top)
            .args(["fetch", "--quiet", "--prune", "origin"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output();
        match o {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let e = String::from_utf8_lossy(&o.stderr);
                f.fetch_failed = Some(
                    e.lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("git fetch failed")
                        .trim()
                        .to_string(),
                );
            }
            Err(e) => f.fetch_failed = Some(format!("cannot run git: {e}")),
        }
    }
    f.branch = git(&top, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    f.upstream = git(
        &top,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    );
    f.default = git(
        &top,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .or_else(|| {
        // a clone made without origin/HEAD: ask origin (it answers "ref: refs/heads/<b>\tHEAD")
        if !fetch {
            return None;
        }
        let out = git(&top, &["ls-remote", "--symref", "origin", "HEAD"])?;
        let line = out.lines().find(|l| l.starts_with("ref: "))?;
        let b = line
            .trim_start_matches("ref: refs/heads/")
            .split('\t')
            .next()?;
        Some(format!("origin/{b}"))
    });
    // changes to tracked files, staged or not
    if let Some(s) = git(&top, &["diff", "--name-only", "HEAD"]) {
        f.dirty = s
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
    }
    if !rel.is_empty() && git(&top, &["ls-files", "--error-unmatch", "--", &rel]).is_none() {
        f.dirty.push(format!("{rel} (not tracked by git)"));
    }
    if let Some(d) = f.default.clone() {
        f.behind = count(&top, &format!("HEAD..{d}"), None);
        f.ahead = count(&top, &format!("{d}..HEAD"), None);
        if !rel.is_empty()
            && let Some(refs) = git(
                &top,
                &[
                    "for-each-ref",
                    "--format=%(refname:short)",
                    "refs/remotes/origin",
                ],
            )
        {
            for b in refs.lines().map(str::trim) {
                if b == d || b == "origin" || b == "origin/HEAD" || b.is_empty() {
                    continue;
                }
                let n = count(&top, &format!("{d}..{b}"), Some(&rel));
                if n > 0 {
                    f.elsewhere.push((b.to_string(), n));
                }
            }
        }
    }
    Some(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> Facts {
        Facts {
            branch: Some("main".into()),
            upstream: Some("origin/main".into()),
            default: Some("origin/main".into()),
            ..Facts::default()
        }
    }

    #[test]
    fn an_up_to_date_checkout_of_the_default_branch_goes_on() {
        assert_eq!(verdict(&ok()), (vec![], vec![]));
        let (stop, note) = verdict(&Facts { ahead: 2, ..ok() });
        assert!(stop.is_empty());
        assert!(note[0].contains("2 commit(s)") && note[0].contains("not pushed"));
    }

    #[test]
    fn only_a_checkout_with_nothing_of_its_own_is_brought_forward() {
        assert!(Facts { behind: 2, ..ok() }.only_behind());
        assert!(!ok().only_behind());
        for f in [
            Facts {
                behind: 1,
                ahead: 1,
                ..ok()
            },
            Facts {
                behind: 1,
                dirty: vec!["runyard.toml".into()],
                ..ok()
            },
            Facts {
                behind: 1,
                fetch_failed: Some("offline".into()),
                ..ok()
            },
            Facts {
                behind: 1,
                upstream: Some("origin/config".into()),
                ..ok()
            },
            Facts {
                behind: 1,
                elsewhere: vec![("origin/x".into(), 1)],
                ..ok()
            },
        ] {
            assert!(!f.only_behind(), "{f:?}");
        }
    }

    #[test]
    fn each_reason_to_stop_is_named() {
        let cases: Vec<(Facts, &str)> = vec![
            (
                Facts { behind: 1, ..ok() },
                "1 commit(s) behind origin/main",
            ),
            (
                Facts {
                    dirty: vec!["runyard.toml".into()],
                    ..ok()
                },
                "not committed (runyard.toml)",
            ),
            (
                Facts {
                    branch: Some("config".into()),
                    upstream: Some("origin/config".into()),
                    ..ok()
                },
                "on config, which follows origin/config",
            ),
            (
                Facts {
                    upstream: None,
                    ..ok()
                },
                "follows no branch of origin",
            ),
            (
                Facts {
                    branch: None,
                    ..ok()
                },
                "detached HEAD",
            ),
            (
                Facts {
                    default: None,
                    ..ok()
                },
                "default branch is not known",
            ),
            (
                Facts {
                    elsewhere: vec![("origin/config".into(), 1)],
                    ..ok()
                },
                "origin/config has 1 commit(s) that change the declaration and are not on origin/main",
            ),
            (
                Facts {
                    fetch_failed: Some("Could not resolve host".into()),
                    ..ok()
                },
                "could not fetch",
            ),
        ];
        for (f, want) in cases {
            let (stop, _) = verdict(&f);
            assert!(stop.iter().any(|s| s.contains(want)), "{want}: {stop:?}");
        }
        // a stop hides the note about unpushed commits: the stop comes first
        let (_, note) = verdict(&Facts {
            behind: 1,
            ahead: 1,
            ..ok()
        });
        assert!(note.is_empty());
    }
}
