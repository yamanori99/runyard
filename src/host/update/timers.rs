//! The maintenance timers: clock (at boot and hourly), recover (at boot and every 2 minutes) and
//! cleanup (daily), and the lock that keeps updates and OS maintenance apart.

use crate::host::{Out, Paths, master::drain, mkdir_mode};
use crate::sys;
use std::fs;
use std::io::Write;

// ---- one update or OS maintenance at a time -------------------------------------------------

/// The lock file names the process that holds it ("PID START"); a file left by a process that no
/// longer exists is taken over. Released when dropped (if still ours).
pub struct Lock {
    path: std::path::PathBuf,
    me: String,
}

impl Drop for Lock {
    fn drop(&mut self) {
        if fs::read_to_string(&self.path).is_ok_and(|t| t.trim() == self.me) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The PID of the process that holds the lock, if one does.
pub fn lock_holder(p: &Paths) -> Option<String> {
    let t = fs::read_to_string(&p.lock).ok()?;
    let mut w = t.split_whitespace();
    let pid = w.next()?.to_string();
    crate::host::owner_alive(&pid, w.next()).then_some(pid)
}

pub fn take_lock(p: &Paths) -> Result<Lock, String> {
    let pid = std::process::id();
    let me = format!("{pid} {}", crate::host::proc_start(pid).unwrap_or_default());
    if let Some(d) = p.lock.parent() {
        let _ = fs::create_dir_all(d);
    }
    let created = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&p.lock)
        .and_then(|mut f| writeln!(f, "{me}"));
    if created.is_err() {
        if let Some(other) = lock_holder(p) {
            return Err(other);
        }
        fs::write(&p.lock, format!("{me}\n")).map_err(|e| e.to_string())?;
    }
    Ok(Lock {
        path: p.lock.clone(),
        me,
    })
}

fn unit_active(unit: &str) -> bool {
    sys::capture("systemctl", &["is-active", "-q", unit]).ok
}

// ---- wreck ----------------------------------------------------------------------------------

/// runyard-wreck (runyard-wreck.timer): clear what something that died left behind. Bring back
/// runners that an update left stopped because it died without cleaning up (SIGKILL, power
/// loss, a crash), finish the record of an OS maintenance reboot, restart runyard-master if it
/// is down, and thaw runners left frozen. Does nothing while an update or OS maintenance runs.
pub fn wreck() -> i32 {
    let p = Paths::get();
    if unit_active("runyard-update.service")
        || lock_holder(&p).is_some()
        || super::osupdate::rebooting(&p)
    {
        return 0;
    }
    let mut out = Prefixed("runyard-wreck: ");
    let rc = match drain::recover(&p, &mut out) {
        Ok(()) => 0,
        Err(_) => 1,
    };
    super::osupdate::after_boot(&p, &mut out);
    crate::host::master::revive(&p, &mut out);
    crate::host::observe::inventory::record_hourly(&p, &mut out);
    // A runner left frozen (a stop that died between its freeze and its stop, or a freeze that
    // a stop did not undo) holds its GitHub session but takes no job. Only when nothing that
    // freezes on purpose is under way: no drain state, and the lock of runyard-master is free.
    if !drain::state_present(&p)
        && let Some(_l) = crate::host::master::lock(&p, false)
    {
        drain::thaw_single(&p, &mut out);
        drain::thaw_stray(&mut out);
    }
    rc
}

pub struct Prefixed(pub &'static str);
impl Out for Prefixed {
    fn line(&mut self, s: &str) {
        crate::host::say(&format!("{}{s}", self.0));
    }
}

// ---- clock ----------------------------------------------------------------------------------

/// Keep the clock right even where NTP cannot get through. A clock that is off makes GitHub
/// reject the runners' sign-in, and a rejected runner stops for good. If NTP reports the clock
/// synchronized, nothing is changed; otherwise the time is taken from GitHub's HTTPS Date header (1 s resolution).
pub fn clock() -> i32 {
    let say = |s: &str| crate::host::say(&format!("runyard-clock: {s}"));
    let wait = crate::host::secs_or("RUNYARD_CLOCK_WAIT", 30.0) as u64;
    let _ = sys::capture("timedatectl", &["set-local-rtc", "0"]);
    for _ in 0..wait.max(1) {
        let o = sys::capture("timedatectl", &["show", "-p", "NTPSynchronized", "--value"]);
        if o.stdout.trim() == "yes" {
            say("NTP reports the clock synchronized; nothing to do");
            return 0;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let mut remote = None;
    for i in 0..6 {
        let o = sys::capture("curl", &["-sSI", "-m", "10", "https://api.github.com/"]);
        if let Some(h) = o.stdout.lines().find_map(|l| {
            let l = l.trim_end_matches('\r');
            l.strip_prefix("date: ")
                .or_else(|| l.strip_prefix("Date: "))
                .map(String::from)
        }) && let Some(t) = crate::host::clock::parse_http_date(&h)
        {
            remote = Some(t);
            break;
        }
        if i < 5 {
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    }
    let Some(remote) = remote else {
        say(
            "NTP is not synchronized and GitHub's Date header could not be read; clock left as it is",
        );
        return 1;
    };
    let skew = crate::host::unix_now() - remote;
    if skew.abs() > 2 {
        let at = format!("@{remote}");
        let o = sys::capture("date", &["-u", "-s", &at]);
        if !o.ok {
            say(&format!("could not set the clock: {}", o.stderr.trim()));
            return 1;
        }
        let _ = sys::capture("hwclock", &["--systohc"]);
        say(&format!(
            "NTP is not synchronized; the clock was {} and is now set from GitHub's time",
            crate::host::clock::describe_skew(skew)
        ));
    } else {
        say(&format!(
            "NTP not synchronized; clock is within 2 s of GitHub's ({skew} s), left as it is"
        ));
    }
    0
}

// ---- cleanup --------------------------------------------------------------------------------

/// Daily: trim old runner diagnostic logs (_diag), the journal and the apt cache, and log free
/// space per instance. Job state is already removed by the hooks after every job.
pub fn cleanup() -> i32 {
    let p = Paths::get();
    let mut out = Prefixed("runyard[cleanup]: ");
    let Ok(root) = crate::host::runner::instances::runner_root(&p) else {
        out.line("STOP: cannot read the config file");
        return 1;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(14 * 86400);
    if let Ok(rd) = fs::read_dir(&root) {
        for e in rd.flatten() {
            let diag = e.path().join("actions-runner/_diag");
            if let Ok(files) = fs::read_dir(&diag) {
                for f in files.flatten() {
                    if let Ok(m) = fs::symlink_metadata(f.path())
                        && m.is_file()
                        && m.modified().is_ok_and(|t| t < cutoff)
                    {
                        let _ = fs::remove_file(f.path());
                    }
                }
            }
            let free = sys::disk_space(&e.path())
                .map(|(f, _)| format!("{}", f >> 30))
                .unwrap_or_else(|| "?".into());
            out.line(&format!(
                "{}: free {free} GiB",
                e.file_name().to_string_lossy()
            ));
        }
    }
    if !sys::capture("journalctl", &["--vacuum-time=30d"]).ok {
        out.line("journal vacuum failed");
    }
    // Not fatal: apt may be locked by unattended-upgrades at this hour.
    if !sys::capture("apt-get", &["-o", "DPkg::Lock::Timeout=300", "clean"]).ok {
        out.line("apt-get clean failed (apt busy?); skipped");
    }
    let _ = mkdir_mode(&p.var_lib, 0o755);
    out.line("done");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("runyard-timers-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_lock_is_taken_once_and_released_by_its_holder() {
        let d = scratch("taken");
        let p = Paths::under(&d);
        let l = take_lock(&p).unwrap();
        // the lock names this process (a test binary, not runyard): not counted as held by
        // runyard, so lock_holder answers None and a second take succeeds by taking it over
        let me = fs::read_to_string(&p.lock).unwrap();
        assert!(me.starts_with(&format!("{} ", std::process::id())));
        drop(l);
        assert!(!p.lock.exists(), "the holder removes the lock when done");
    }

    #[test]
    fn a_lock_left_by_a_process_that_is_gone_is_taken_over() {
        let d = scratch("gone");
        let p = Paths::under(&d);
        fs::create_dir_all(p.lock.parent().unwrap()).unwrap();
        // a PID that cannot be a live process
        fs::write(&p.lock, "4294967 1\n").unwrap();
        assert_eq!(lock_holder(&p), None);
        let l = take_lock(&p).unwrap();
        assert!(
            fs::read_to_string(&p.lock)
                .unwrap()
                .starts_with(&std::process::id().to_string())
        );
        drop(l);
        assert!(!p.lock.exists());
    }

    #[test]
    fn a_lock_taken_over_by_another_is_not_removed_by_the_first() {
        let d = scratch("other");
        let p = Paths::under(&d);
        let l = take_lock(&p).unwrap();
        fs::write(&p.lock, "4294967 1\n").unwrap();
        drop(l);
        assert_eq!(fs::read_to_string(&p.lock).unwrap(), "4294967 1\n");
    }

    #[test]
    fn a_garbled_lock_names_no_holder() {
        let d = scratch("garbled");
        let p = Paths::under(&d);
        fs::create_dir_all(p.lock.parent().unwrap()).unwrap();
        for t in ["", "x y", "\n"] {
            fs::write(&p.lock, t).unwrap();
            assert_eq!(lock_holder(&p), None, "{t:?}");
        }
    }
}
