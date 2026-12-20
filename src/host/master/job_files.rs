//! What root tells the job hooks of one runner. A job runs as its runner's user inside the
//! runner's unit, and the unit does not see runyard's own state (the seats, what runyard-scout
//! found on GitHub, the records of past jobs: InaccessiblePaths of runyard-runner@.service),
//! because that state is about every repository this host serves. The few things a job's hooks
//! need to know about their own runner are written here, one file each, by the roles that run as
//! root: `<kind>.<unit>` in /run/runyard-job, readable by root and by the group of that runner's
//! user only.
//!
//! - `seat`: the runner holds a seat (seat-check wrote it; the job-started hook refuses a job
//!   without it).
//! - `stopped`: runyard-master stopped the steps of its job for lack of memory, and why.
//! - `stuck`: the queued jobs of its repository that GitHub has not handed to idle runners.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const SEAT: &str = "seat";
pub const STOPPED: &str = "stopped";
pub const STUCK: &str = "stuck";

pub fn dir() -> PathBuf {
    PathBuf::from(
        crate::host::test_env("RUNYARD_JOB_DIR").unwrap_or_else(|| "/run/runyard-job".into()),
    )
}

pub fn file(kind: &str, unit: &str) -> PathBuf {
    file_in(&dir(), kind, unit)
}

fn file_in(d: &Path, kind: &str, unit: &str) -> PathBuf {
    d.join(format!("{kind}.{unit}"))
}

/// The group of the runner's user (None: not a runner unit, or no such user).
fn group_of(unit: &str) -> Option<u32> {
    let key = unit
        .strip_prefix(crate::runner_names::UNIT_PREFIX)?
        .strip_suffix(".service")?;
    let user = crate::instance::user_of(key);
    if user.is_empty() {
        return None;
    }
    let c = CString::new(user).ok()?;
    // SAFETY: getpwnam returns a pointer into static storage or null; we copy the field at once.
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        (!pw.is_null()).then(|| (*pw).pw_gid)
    }
}

/// Whose the unit's files become. None: they stay the caller's (not root, or a test, whose
/// runners have no users). Some(None): the runner has no user.
fn owner(unit: &str) -> Option<Option<u32>> {
    (crate::sys::is_root() && !crate::host::testing()).then(|| group_of(unit))
}

/// Write `<kind>.<unit>` for that runner's hooks only: as root (every role that calls this on a
/// host) the file goes to the group of the runner's user before it gets its name, and without
/// that user nothing is written. Not as root the file stays the caller's.
pub fn put(kind: &str, unit: &str, data: &[u8]) -> io::Result<()> {
    let group = match owner(unit) {
        Some(None) => return Err(io::Error::other(format!("no user of the runner {unit}"))),
        g => g.flatten(),
    };
    put_in(&dir(), kind, unit, data, group)
}

fn put_in(d: &Path, kind: &str, unit: &str, data: &[u8], group: Option<u32>) -> io::Result<()> {
    if !crate::instance::valid_unit(unit) {
        return Err(io::Error::other(format!("not a runner unit: {unit}")));
    }
    crate::host::mkdir_mode(d, 0o755)?;
    let path = file_in(d, kind, unit);
    let tmp = d.join(format!(".{kind}.{unit}.new.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let done = (|| {
        fs::write(&tmp, data)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o640))?;
        if let Some(gid) = group {
            std::os::unix::fs::chown(&tmp, Some(0), Some(gid))?;
        }
        fs::rename(&tmp, &path)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

pub fn remove(kind: &str, unit: &str) {
    let _ = fs::remove_file(file(kind, unit));
}

/// The units that have a file of this kind.
pub fn units(kind: &str) -> Vec<String> {
    units_in(&dir(), kind)
}

fn units_in(d: &Path, kind: &str) -> Vec<String> {
    let prefix = format!("{kind}.");
    let mut v: Vec<String> = fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let u = n.strip_prefix(&prefix)?;
            crate::instance::valid_unit(u).then(|| u.to_string())
        })
        .collect();
    v.sort();
    v
}

/// For runyard-master, every few seconds: each runner that holds a seat is told the stuck jobs
/// of its own repository (runyard-scout's list names those of every repository). `repo_of`: the
/// repository (owner/repo) a unit serves, None when that is not known now; then it is told none.
pub fn tell_stuck(holders: &[String], repo_of: &dyn Fn(&str) -> Option<String>) {
    let all = super::stuck::read(&super::stuck::path());
    tell_stuck_in(&dir(), &all, holders, repo_of, &owner);
}

fn tell_stuck_in(
    d: &Path,
    all: &[super::stuck::Stuck],
    holders: &[String],
    repo_of: &dyn Fn(&str) -> Option<String>,
    // None: the file stays the caller's (not root); Some(None): the runner has no user
    group: &dyn Fn(&str) -> Option<Option<u32>>,
) {
    for u in units_in(d, STUCK) {
        if !holders.contains(&u) {
            let _ = fs::remove_file(file_in(d, STUCK, &u));
        }
    }
    for u in holders {
        let mine: Vec<super::stuck::Stuck> = repo_of(u)
            .map(|repo| {
                all.iter()
                    .filter(|s| s.repo.eq_ignore_ascii_case(&repo))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let text = super::stuck::text(&mine);
        let f = file_in(d, STUCK, u);
        if text.is_empty() {
            let _ = fs::remove_file(&f);
        } else if fs::read_to_string(&f).ok().as_deref() != Some(text.as_str()) {
            match group(u) {
                Some(None) => {}
                g => {
                    let _ = put_in(d, STUCK, u, text.as_bytes(), g.flatten());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::stuck::{self, Stuck};
    use super::*;

    #[test]
    fn a_runner_is_told_only_the_stuck_jobs_of_its_own_repository() {
        let d = std::env::temp_dir().join(format!("runyard-jobfiles-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let (a, b, gone) = (
            "runyard-runner@acme.app.1.service".to_string(),
            "runyard-runner@acme.paper.1.service".to_string(),
            "runyard-runner@acme.old.1.service".to_string(),
        );
        let job = |repo: &str, n: u64| Stuck {
            repo: repo.into(),
            url: format!("https://github.com/{repo}/actions/runs/{n}/job/{n}"),
            minutes: 12,
        };
        let all = [job("acme/app", 1), job("acme/paper", 2)];
        put_in(&d, STUCK, &gone, b"x\n", None).unwrap();
        let repo_of = |u: &str| u.contains(".app.").then(|| "Acme/App".to_string());
        tell_stuck_in(&d, &all, &[a.clone(), b.clone()], &repo_of, &|_| None);
        assert_eq!(
            stuck::read(&file_in(&d, STUCK, &a)),
            vec![job("acme/app", 1)]
        );
        // a runner whose repository is not known now is told nothing, and one without a seat
        // keeps no file
        assert!(!file_in(&d, STUCK, &b).exists());
        assert!(!file_in(&d, STUCK, &gone).exists());
        // not for everyone to read (as root it also goes to the runner's group)
        let mode = fs::metadata(file_in(&d, STUCK, &a)).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o640);
        // nothing stuck any more: the file goes
        tell_stuck_in(&d, &[], std::slice::from_ref(&a), &repo_of, &|_| None);
        assert!(units_in(&d, STUCK).is_empty());
        assert!(put_in(&d, SEAT, "not-a-unit", b"", None).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
