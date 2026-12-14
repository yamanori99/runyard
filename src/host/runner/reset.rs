//! A runner put back to a clean state by root before each start (`host reset-runner KEY`, the
//! template's `ExecStartPre=+`).
//!
//! The job-completed hook already empties the work area and the home directory, but it runs as
//! the runner's user, within the job: a job can keep it from running, or write files back after
//! it. So before every start of the runner, when none of its processes is left in the unit, root
//! does it again: processes of the runner's user outside the unit are killed, the home directory
//! keeps only the runner (`actions-runner`) and the work area, the shell init files are written
//! again from /etc/skel, and the work area keeps only the runner's own mapping. If this fails, the
//! runner does not start (and says why in its journal).

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// What the home directory keeps besides the shell init files.
const HOME_KEEP: &[&str] = &["actions-runner", "work"];
/// The shell init files, written again from the skeleton.
const SKEL: &[&str] = &[".bashrc", ".profile", ".bash_logout"];
/// What the work area keeps: the runner's mapping of workflows to directories (it makes the
/// directories again when they are missing).
const WORK_KEEP: &[&str] = &["_PipelineMapping"];

/// The user's id and group id, from the passwd database.
fn ids(user: &str) -> Option<(u32, u32)> {
    let c = std::ffi::CString::new(user).ok()?;
    // SAFETY: getpwnam returns a pointer into static storage or null; the fields are copied at once.
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() {
            None
        } else {
            Some(((*pw).pw_uid, (*pw).pw_gid))
        }
    }
}

/// The processes whose real user is `uid`.
fn processes_of(uid: u32) -> Vec<i32> {
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("Uid:"))
                        .and_then(|l| l.split_whitespace().next()?.parse::<u32>().ok())
                })
                == Some(uid)
        })
        .collect()
}

/// Delete one entry without following links and without crossing into another file system.
fn remove_entry(path: &Path, dev: u64) -> Result<(), String> {
    let m = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if m.is_dir() {
        if m.dev() != dev {
            return Err(format!(
                "{} is another file system; not deleted",
                path.display()
            ));
        }
        // remove_dir_all does not follow symbolic links
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .map_err(|e| format!("cannot delete {}: {e}", path.display()))
}

/// Delete what `dir` holds except the names in `keep`; what it deleted.
fn prune(dir: &Path, keep: &[&str], dev: u64) -> Result<Vec<String>, String> {
    let mut gone = Vec::new();
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(gone),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if keep.contains(&n.as_str()) {
            continue;
        }
        remove_entry(&e.path(), dev)?;
        gone.push(n);
    }
    Ok(gone)
}

/// Write `text` as a new file owned by uid:gid (an entry of that name is deleted first, so that a
/// link a job left there is not followed).
fn write_new(path: &Path, text: &[u8], uid: u32, gid: u32, dev: u64) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok() {
        remove_entry(path, dev)?;
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    f.write_all(text)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    std::os::unix::fs::fchown(&f, Some(uid), Some(gid))
        .map_err(|e| format!("cannot chown {}: {e}", path.display()))
}

/// Put the home directory `home` (of uid:gid) back: what `reset` does once the processes are
/// gone. What was deleted that the hook should have deleted (a sign that it did not run, or
/// that something wrote after it), as names.
pub fn clean(home: &Path, skel: &Path, uid: u32, gid: u32) -> Result<Vec<String>, String> {
    let m = fs::symlink_metadata(home).map_err(|e| format!("{}: {e}", home.display()))?;
    if !m.is_dir() || m.uid() != uid {
        return Err(format!(
            "{} is not a directory of the runner's user",
            home.display()
        ));
    }
    let dev = m.dev();
    let mut keep: Vec<&str> = HOME_KEEP.to_vec();
    keep.extend_from_slice(SKEL);
    let mut found: Vec<String> = prune(home, &keep, dev)?
        .into_iter()
        .map(|n| format!("~/{n}"))
        .collect();
    for n in SKEL {
        let text = fs::read(skel.join(n)).unwrap_or_default();
        let f = home.join(n);
        if fs::read(&f).ok().as_deref() != Some(text.as_slice())
            || fs::symlink_metadata(&f).is_ok_and(|m| !m.is_file() || m.uid() != uid)
        {
            if fs::symlink_metadata(&f).is_ok() {
                found.push(format!("~/{n} (changed)"));
            }
            write_new(&f, &text, uid, gid, dev)?;
        }
    }
    let work = home.join("work");
    let wm = fs::symlink_metadata(&work).ok();
    if wm.as_ref().is_some_and(|m| !m.is_dir()) {
        remove_entry(&work, dev)?;
    }
    if wm.as_ref().is_none_or(|m| !m.is_dir()) {
        fs::create_dir(&work).map_err(|e| format!("cannot make {}: {e}", work.display()))?;
        std::os::unix::fs::chown(&work, Some(uid), Some(gid))
            .map_err(|e| format!("cannot chown {}: {e}", work.display()))?;
    }
    found.extend(
        prune(&work, WORK_KEEP, dev)?
            .into_iter()
            // (_temp is left by the hook on purpose: the runner reads it after the hook)
            .filter(|n| n.starts_with('_') && n != "_temp")
            .map(|n| format!("~/work/{n}")),
    );
    Ok(found)
}

/// `host reset-runner KEY`, as root before the runner starts.
pub fn reset(p: &crate::host::Paths, key: &str) -> Result<String, String> {
    if !crate::target::valid_key(key) {
        return Err(format!("not a runner key: {key}"));
    }
    let user = crate::instance::user_of(key);
    let (uid, gid) = ids(&user).ok_or_else(|| format!("{user} has no passwd entry"))?;
    if uid == 0 {
        return Err(format!("{user} is root"));
    }
    let home: PathBuf = super::instances::runner_root(p)?.join(key);
    // the unit has none of its processes left now; any other process of the user escaped it
    let mut killed = Vec::new();
    for _ in 0..10 {
        let left = processes_of(uid);
        if left.is_empty() {
            break;
        }
        for pid in &left {
            // SAFETY: kill has no memory preconditions.
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        killed.extend(left);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if !processes_of(uid).is_empty() {
        return Err(format!(
            "processes of {user} outside its runner unit do not end; the runner does not start"
        ));
    }
    let found = clean(&home, Path::new("/etc/skel"), uid, gid)?;
    let mut said = String::from("clean");
    if !killed.is_empty() {
        killed.sort_unstable();
        killed.dedup();
        said.push_str(&format!(
            "; killed processes of {user} outside its runner unit: {}",
            killed
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if !found.is_empty() {
        said.push_str(&format!(
            "; removed what the last job left: {}",
            found.join(", ")
        ));
    }
    Ok(said)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> (u32, u32) {
        // SAFETY: getuid and getgid have no preconditions.
        unsafe { (libc::getuid(), libc::getgid()) }
    }

    #[test]
    fn a_home_is_put_back() {
        let t = std::env::temp_dir().join(format!("runyard-reset-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let (home, skel, outside) = (t.join("home"), t.join("skel"), t.join("outside"));
        for d in [
            &home,
            &skel,
            &outside,
            &home.join("actions-runner/bin"),
            &home.join("work/_tool/node"),
            &home.join("work/_PipelineMapping"),
            &home.join("work/repo/repo"),
            &home.join(".cache/x"),
        ] {
            let _ = fs::create_dir_all(d);
        }
        let _ = fs::write(skel.join(".bashrc"), "skel bashrc\n");
        let _ = fs::write(skel.join(".profile"), "skel profile\n");
        let _ = fs::write(outside.join("secret"), "keep me\n");
        // a link a job left in place of .profile must not be followed
        let _ = std::os::unix::fs::symlink(outside.join("secret"), home.join(".profile"));
        let _ = fs::write(home.join(".bashrc"), "evil\n");
        let _ = fs::write(home.join("actions-runner/bin/Runner.Listener"), "x");
        let (uid, gid) = me();
        let found = clean(&home, &skel, uid, gid).unwrap_or_default();
        let mut names: Vec<String> = fs::read_dir(&home)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        assert_eq!(
            names,
            [
                ".bash_logout",
                ".bashrc",
                ".profile",
                "actions-runner",
                "work"
            ]
        );
        assert_eq!(
            fs::read_to_string(home.join(".bashrc")).unwrap_or_default(),
            "skel bashrc\n"
        );
        assert_eq!(
            fs::read_to_string(home.join(".profile")).unwrap_or_default(),
            "skel profile\n"
        );
        assert_eq!(
            fs::read_to_string(outside.join("secret")).unwrap_or_default(),
            "keep me\n"
        );
        assert!(home.join("actions-runner/bin/Runner.Listener").is_file());
        assert!(home.join("work/_PipelineMapping").is_dir());
        assert!(!home.join("work/_tool").exists());
        assert!(!home.join("work/repo").exists());
        assert!(found.contains(&"~/.cache".to_string()), "{found:?}");
        assert!(found.contains(&"~/work/_tool".to_string()), "{found:?}");
        assert!(
            found.contains(&"~/.bashrc (changed)".to_string()),
            "{found:?}"
        );
        let _ = fs::remove_dir_all(&t);
    }
}
