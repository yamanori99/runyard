//! `runyard host update`: run the bootstrap on this host detached from the terminal, and show
//! its output. `runyard init --host <host>|update` calls this over SSH (through
//! host/run-update.sh, which builds this program first). The bootstrap runs as the transient
//! systemd unit lab-runner-update, so it does not depend on the SSH session: Ctrl-C or a lost
//! connection ends only the view; the update goes on and starts the runners again when it ends.
//! Exit code: that of the bootstrap (1 if it ended without recording one).

use super::{Paths, drain, say};
use crate::sys;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

const UNIT: &str = "lab-runner-update.service";

fn running() -> bool {
    unit_running(UNIT)
}

/// Is a (transient) unit still there?
pub fn unit_running(unit: &str) -> bool {
    matches!(
        sys::capture("systemctl", &["is-active", unit])
            .stdout
            .trim(),
        "active" | "activating" | "deactivating" | "reloading"
    )
}

fn read_result(p: &Paths) -> Option<(i32, String)> {
    let t = fs::read_to_string(&p.update_result).ok()?;
    let mut w = t.split_whitespace();
    let rc = w.next()?.parse().ok()?;
    Some((rc, w.next().unwrap_or("").to_string()))
}

/// After the unit has ended: pass on the exit code the bootstrap recorded. Without one, say what
/// is known.
fn finish(p: &Paths, host: &str) -> i32 {
    if let Some((rc, _)) = read_result(p) {
        return rc;
    }
    say(&format!(
        "the update on {host} ended without recording a result."
    ));
    if fs::metadata(&p.update_out).map(|m| m.len()).unwrap_or(0) == 0 {
        say(
            "the bootstrap printed nothing, so it most likely did not start. What systemd logged for lab-runner-update.service:",
        );
        let j = sys::capture(
            "journalctl",
            &["-u", UNIT, "-n", "15", "--no-pager", "-o", "cat"],
        );
        for l in j.stdout.lines() {
            say(&format!("  | {l}"));
        }
    } else {
        say(&format!(
            "it was killed, or it stopped before its first step; its output is above and in {}.",
            p.update_out.display()
        ));
    }
    let leftover = drain::leftover(p);
    let active = drain::units_active();
    let mut down: Vec<String> = drain::units_enabled()
        .into_iter()
        .filter(|u| !active.contains(u))
        .collect();
    down.sort();
    if down.is_empty() {
        say("every enabled runner service is running.");
    } else {
        say(&format!("runner services not running: {}", down.join(" ")));
        if leftover
            && sys::capture(
                "systemctl",
                &["is-enabled", "-q", "lab-runner-recover.timer"],
            )
            .ok
        {
            say("lab-runner-recover.timer starts the ones an update stopped within 2 minutes.");
        } else {
            say(&format!(
                "nothing starts them automatically on this host yet. Run the update again; it starts every enabled runner when it ends. To start them without updating: runyard start --host {host}"
            ));
        }
    }
    say(&format!("check with: runyard status --host {host}"));
    1
}

/// Show the output file from byte `from` on, until the unit has ended. Err(130) when the view is
/// closed by a signal (the update goes on).
fn follow(p: &Paths, host: &str, from: u64) -> Result<(), i32> {
    follow_unit(
        UNIT,
        &p.update_out,
        from,
        &format!(
            "view closed; the update continues on {host}. Watch: runyard update --host {host} --follow   Stop: runyard update --host {host} --cancel"
        ),
    )
}

/// Show `out` from byte `from` on while `unit` runs; on a signal print `closed` and return
/// Err(130) (the unit goes on).
pub fn follow_unit(unit: &str, out: &Path, mut from: u64, closed: &str) -> Result<(), i32> {
    super::guard_signals();
    loop {
        let alive = unit_running(unit);
        if let Ok(mut f) = fs::File::open(out) {
            let _ = f.seek(SeekFrom::Start(from));
            let mut buf = vec![];
            if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                from += buf.len() as u64;
                let mut o = std::io::stdout().lock();
                let _ = o.write_all(&buf);
                let _ = o.flush();
            }
        }
        if super::interrupted().is_some() {
            say("");
            say(closed);
            return Err(130);
        }
        if !alive {
            return Ok(());
        }
        super::nap(0.3);
    }
}

pub struct Opts {
    pub follow: bool,
    pub cancel: bool,
    pub color: bool,
    pub utf8: bool,
    pub args: Vec<String>,
}

pub fn main(o: Opts) -> i32 {
    if !sys::is_root() && !super::testing() {
        eprintln!("runyard: host update must run as root");
        return 1;
    }
    let p = Paths::get();
    let host = super::hostname();
    if o.follow {
        if running() {
            return match follow(&p, &host, 0) {
                Ok(()) => finish(&p, &host),
                Err(c) => c,
            };
        }
        say(&format!("no update is running on {host}."));
        if let Some((rc, when)) = read_result(&p) {
            say(&format!(
                "the last one ended at {when} with exit code {rc}; its output is in {}",
                p.update_out.display()
            ));
        }
        return 0;
    }
    if o.cancel {
        if !running() {
            say(&format!(
                "no update is running on {host}; nothing to cancel."
            ));
            return 0;
        }
        let size = fs::metadata(&p.update_out).map(|m| m.len()).unwrap_or(0);
        say(&format!(
            "stopping the update on {host}; it starts the runners again before it ends ..."
        ));
        let _ = sys::capture("systemctl", &["stop", UNIT]);
        if let Ok(mut f) = fs::File::open(&p.update_out) {
            let _ = f.seek(SeekFrom::Start(size));
            let mut s = String::new();
            let _ = f.read_to_string(&mut s);
            print!("{s}");
        }
        return 0;
    }
    for d in [p.update_out.parent(), p.update_result.parent()]
        .into_iter()
        .flatten()
    {
        let _ = super::mkdir_mode(d, 0o755);
    }
    // Two of these started at the same moment: only one may reset the output and the result.
    let lock_path = p
        .update_result
        .parent()
        .unwrap_or(Path::new("/"))
        .join(".run-update.lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path);
    // SAFETY: flock on a descriptor we own (released when `lock` is dropped).
    let locked = lock
        .as_ref()
        .is_ok_and(|f| unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0);
    if !locked || running() {
        say(&format!(
            "an update is already running on {host}; showing it instead of starting another."
        ));
        std::thread::sleep(std::time::Duration::from_secs(1));
        return match follow(&p, &host, 0) {
            Ok(()) => finish(&p, &host),
            Err(c) => c,
        };
    }
    let _ = fs::write(&p.update_out, b"");
    let _ = fs::remove_file(&p.update_result);
    let _ = sys::capture("systemctl", &["reset-failed", UNIT]);
    let exe = std::env::current_exe()
        .map(|e| e.display().to_string())
        .unwrap_or_else(|_| "/usr/local/bin/lab-runner".into());
    // What the unit runs: this program's bootstrap (tests: a stand-in program).
    let mut target: Vec<String> = match super::test_env("LAB_RUNNER_UPDATE_BOOTSTRAP") {
        Some(b) => vec![b],
        None => vec![exe.clone(), "host".into(), "bootstrap".into()],
    };
    target.extend(o.args.iter().cloned());
    let out = p.update_out.display().to_string();
    // systemd expands $VAR and ${VAR} in a unit's command line: no dollar sign may reach it.
    for a in std::iter::once(&out).chain(&target) {
        if a.contains('$') {
            eprintln!("runyard: refusing an argument that contains a dollar sign: {a}");
            return 1;
        }
    }
    let mut cmd = std::process::Command::new("systemd-run");
    cmd.args([
        "--quiet",
        "--unit=lab-runner-update",
        "--slice=runyard-system.slice",
        "--description=runyard update (runyard host bootstrap)",
        "-p",
        "KillMode=mixed",
        "-p",
        "TimeoutStopSec=600",
        // A transient system unit has no HOME; git and rustup look for one.
        "--setenv=HOME=/root",
    ]);
    if o.color {
        cmd.arg("--setenv=LAB_RUNNER_FORCE_COLOR=1");
    }
    if o.utf8 {
        cmd.args(["--setenv=LANG=C.UTF-8", "--setenv=LC_ALL=C.UTF-8"]);
    }
    // KillMode=mixed: `systemctl stop` signals only the bootstrap, which then stops its step and
    // starts the runners again; whatever is left after it exits is killed.
    cmd.arg(&exe)
        .args(["host", "run-logged", &out])
        .args(&target);
    let started = cmd.status().map(|s| s.success()).unwrap_or(false);
    drop(lock);
    if !started {
        eprintln!(
            "runyard: could not start lab-runner-update.service with systemd-run; running the bootstrap in this session instead"
        );
        let Some((prog, args)) = target.split_first() else {
            return 1;
        };
        let st = std::process::Command::new(prog).args(args).status();
        return st.ok().and_then(|s| s.code()).unwrap_or(1);
    }
    match follow(&p, &host, 0) {
        Ok(()) => finish(&p, &host),
        Err(c) => c,
    }
}

/// `host run-logged OUT CMD...`: run CMD with its output appended to OUT (the update unit's
/// command; the unit's own output goes to the journal).
pub fn run_logged(out: &str, cmd: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;
    let Some((prog, args)) = cmd.split_first() else {
        return 2;
    };
    let f = match fs::OpenOptions::new().create(true).append(true).open(out) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("runyard: cannot open {out}: {e}");
            return 1;
        }
    };
    let f2 = match f.try_clone() {
        Ok(x) => x,
        Err(_) => return 1,
    };
    let err = std::process::Command::new(prog)
        .args(args)
        .stdout(f)
        .stderr(f2)
        .exec();
    eprintln!("runyard: cannot run {prog}: {err}");
    1
}
