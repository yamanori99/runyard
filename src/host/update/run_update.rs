//! `runyard host update`: run the bootstrap on this host detached from the terminal, and show
//! its output. `runyard init --host <host>|update` calls this over SSH (through
//! host/run-update.sh, which builds this program first). The bootstrap runs as the transient
//! systemd unit runyard-update, so it does not depend on the SSH session: Ctrl-C or a lost
//! connection ends only the view; the update goes on and starts the runners again when it ends.
//! Exit code: that of the bootstrap (1 if it ended without recording one).

use crate::host::{Paths, master::drain, say};
use crate::sys;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

const UNIT: &str = "runyard-update.service";

fn running() -> bool {
    unit_running(UNIT)
}

/// Is a (transient) unit still there?
pub fn unit_running(unit: &str) -> bool {
    // systemd answers with a state; no answer (systemd re-executing itself, as a package upgrade
    // or needrestart makes it do in the middle of apt) is no reason to think the unit ended
    for _ in 0..40 {
        if let Some(running) =
            unit_state_running(&sys::capture("systemctl", &["is-active", unit]).stdout)
        {
            return running;
        }
        crate::host::nap(0.5);
    }
    false
}

/// What `systemctl is-active` printed says: running, ended, or no answer (None).
fn unit_state_running(said: &str) -> Option<bool> {
    match said.trim() {
        "active" | "activating" | "deactivating" | "reloading" | "refreshing" => Some(true),
        "inactive" | "failed" | "maintenance" => Some(false),
        _ => None,
    }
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
            "the bootstrap printed nothing, so it most likely did not start. What systemd logged for runyard-update.service:",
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
        if leftover && sys::capture("systemctl", &["is-enabled", "-q", "runyard-wreck.timer"]).ok {
            say("runyard-wreck.timer starts the ones an update stopped within 2 minutes.");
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
            "view closed; the update continues on {host}. Watch: runyard sync --host {host} --watch   Stop: runyard sync --host {host} --cancel"
        ),
    )
}

/// How long a unit must be seen ended before the view takes it as the end.
const SETTLE: Duration = Duration::from_secs(10);

/// Show `out` from byte `from` on while `unit` runs; on a signal print `closed` and return
/// Err(130) (the unit goes on).
pub fn follow_unit(unit: &str, out: &Path, from: u64, closed: &str) -> Result<(), i32> {
    let mut view = View::new(std::io::IsTerminal::is_terminal(&std::io::stdout()));
    let r = follow_unit_with(unit, out, from, &mut |b| {
        let shown = view.feed(b);
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(shown.as_bytes());
        let _ = o.flush();
    });
    crate::out::part(&view.end());
    if r.is_err() {
        say("");
        say(closed);
    }
    r
}

/// [`follow_unit`] for a machine that lays the lines out itself (they are events, JSON lines):
/// the file's bytes as they are, never wrapped or rewritten for this terminal, which may be
/// `ssh -t`'s; on a signal, `closed` as a warning event.
pub fn follow_unit_events(unit: &str, out: &Path, from: u64, closed: &str) -> Result<(), i32> {
    let r = follow_unit_with(unit, out, from, &mut |b| {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(b);
        let _ = o.flush();
    });
    if r.is_err() {
        crate::host::write_events();
        crate::host::tell(crate::report::Event::Warn {
            text: closed.into(),
        });
    }
    r
}

/// [`follow_unit`], each new piece of the file to `shown`.
pub fn follow_unit_with(
    unit: &str,
    out: &Path,
    mut from: u64,
    shown: &mut dyn FnMut(&[u8]),
) -> Result<(), i32> {
    crate::host::guard_signals();
    let mut gone_since: Option<Instant> = None;
    loop {
        let alive = unit_running(unit);
        if let Ok(mut f) = fs::File::open(out) {
            // a new update empties the file first: what is there now is all new
            if f.metadata().is_ok_and(|m| m.len() < from) {
                from = 0;
            }
            let _ = f.seek(SeekFrom::Start(from));
            let mut buf = vec![];
            if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                from += buf.len() as u64;
                shown(&buf);
            }
        }
        if crate::host::interrupted().is_some() {
            return Err(130);
        }
        // While systemd re-executes itself (a package's postinst during apt), it can say for a
        // moment that a running unit is inactive: the end counts once it has held for a while.
        if alive {
            gone_since = None;
        } else if gone_since.get_or_insert_with(Instant::now).elapsed() >= SETTLE {
            return Ok(());
        }
        crate::host::nap(0.3);
    }
}

/// The output of an update as it is shown. The update runs as a unit and writes a file, so a step
/// that takes a while says "... <step>" on a line of its own and "✓ <step>" when done. Shown on a
/// terminal, the "..." line is replaced by the one that ends its step, unless the step said
/// something in between; elsewhere (a log, a pipe) every line stays.
pub struct View {
    tty: bool,
    /// What came after the last full line.
    rest: Vec<u8>,
    /// The step whose "..." line was shown last, without its newline.
    open: Option<String>,
    /// The terminal's width: longer lines are wrapped, indented as they began.
    width: usize,
}

impl View {
    pub fn new(tty: bool) -> View {
        View {
            tty,
            rest: vec![],
            open: None,
            width: if tty { crate::ui::columns() } else { 0 },
        }
    }

    /// What to write for `bytes` of the output.
    pub fn feed(&mut self, bytes: &[u8]) -> String {
        if !self.tty {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        self.rest.extend_from_slice(bytes);
        let mut shown = String::new();
        while let Some(i) = self.rest.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.rest.drain(..=i).collect();
            line.pop();
            let line = String::from_utf8_lossy(&line).into_owned();
            shown.push_str(&self.line(&line));
        }
        shown
    }

    /// What is left to write when the output ends.
    pub fn end(&mut self) -> String {
        let mut shown = String::new();
        if !self.rest.is_empty() {
            let rest = std::mem::take(&mut self.rest);
            shown.push_str(&self.line(&String::from_utf8_lossy(&rest)));
        }
        if self.open.take().is_some() {
            shown.push('\n');
        }
        shown
    }

    fn line(&mut self, line: &str) -> String {
        let plain = plain(line);
        let plain = plain.trim_start();
        let mut shown = String::new();
        if let Some(step) = self.open.take() {
            let done = ["✓ ", "✗ ", "ok ", "XX "].iter().any(|m| {
                plain.strip_prefix(m).is_some_and(|r| {
                    r.strip_prefix(step.as_str())
                        .is_some_and(|t| t.is_empty() || t.starts_with(' '))
                })
            });
            shown.push_str(if done { "\r\x1b[K" } else { "\n" });
        }
        match plain.strip_prefix("... ") {
            Some(step) => {
                self.open = Some(step.trim_end().to_string());
                shown.push_str(line);
            }
            None if self.width > 0 && textwrap::core::display_width(line) > self.width => {
                let indent = " ".repeat(line.len() - line.trim_start().len());
                let more = format!("{indent}  ");
                let o = textwrap::Options::new(self.width)
                    .initial_indent(&indent)
                    .subsequent_indent(&more);
                for l in textwrap::wrap(line.trim_start(), o) {
                    shown.push_str(&l);
                    shown.push('\n');
                }
            }
            None => {
                shown.push_str(line);
                shown.push('\n');
            }
        }
        shown
    }
}

/// A line without its colours (ESC [ ... m).
fn plain(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub struct Opts {
    pub follow: bool,
    pub cancel: bool,
    /// Start it and return without showing its output.
    pub detach: bool,
    /// (new program, its build): this program runs it and checks the host after the switch
    /// (host/supervise.rs).
    pub supervise: Option<(String, String)>,
    pub color: bool,
    pub utf8: bool,
    pub args: Vec<String>,
}

pub fn main(o: Opts) -> i32 {
    if !sys::is_root() && !crate::host::testing() {
        crate::out::error("runyard: host update must run as root");
        return 1;
    }
    let p = Paths::get();
    let host = crate::host::hostname();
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
            crate::out::part(&s);
        }
        return 0;
    }
    for d in [p.update_out.parent(), p.update_result.parent()]
        .into_iter()
        .flatten()
    {
        let _ = crate::host::mkdir_mode(d, 0o755);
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
        if o.detach {
            say(&format!(
                "an update is already running on {host}; nothing was started"
            ));
            return 1;
        }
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
        .unwrap_or_else(|_| "/usr/local/bin/runyard".into());
    // What the unit runs: this program's bootstrap (tests: a stand-in program).
    let mut target: Vec<String> = match (
        crate::host::test_env("RUNYARD_UPDATE_BOOTSTRAP"),
        &o.supervise,
    ) {
        (Some(b), _) => vec![b],
        (None, Some((new, token))) => vec![
            exe.clone(),
            "host".into(),
            "supervise".into(),
            "--new".into(),
            new.clone(),
            "--token".into(),
            token.clone(),
        ],
        (None, None) => vec![exe.clone(), "host".into(), "bootstrap".into()],
    };
    target.extend(o.args.iter().cloned());
    let out = p.update_out.display().to_string();
    // systemd expands $VAR and ${VAR} in a unit's command line: no dollar sign may reach it.
    for a in std::iter::once(&out).chain(&target) {
        if a.contains('$') {
            crate::out::error(&format!(
                "runyard: refusing an argument that contains a dollar sign: {a}"
            ));
            return 1;
        }
    }
    let mut cmd = std::process::Command::new("systemd-run");
    cmd.args([
        "--quiet",
        "--unit=runyard-update",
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
        cmd.arg("--setenv=RUNYARD_FORCE_COLOR=1");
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
    if !started && o.detach {
        crate::out::error("runyard: could not start runyard-update.service with systemd-run");
        return 1;
    }
    if !started {
        crate::out::error(
            "runyard: could not start runyard-update.service with systemd-run; running the bootstrap in this session instead",
        );
        let Some((prog, args)) = target.split_first() else {
            return 1;
        };
        let st = std::process::Command::new(prog).args(args).status();
        return st.ok().and_then(|s| s.code()).unwrap_or(1);
    }
    if o.detach {
        say(&format!(
            "the update runs on {host} as {UNIT}; its output: {}",
            p.update_out.display()
        ));
        return 0;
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
            crate::out::error(&format!("runyard: cannot open {out}: {e}"));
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
    crate::out::error(&format!("runyard: cannot run {prog}: {err}"));
    1
}

#[cfg(test)]
mod tests {
    use super::{View, unit_state_running};

    #[test]
    fn no_answer_from_systemd_is_not_the_end_of_a_unit() {
        assert_eq!(unit_state_running("active\n"), Some(true));
        assert_eq!(unit_state_running("inactive\n"), Some(false));
        assert_eq!(unit_state_running("failed"), Some(false));
        assert_eq!(unit_state_running(""), None);
        assert_eq!(unit_state_running("unknown"), None);
    }

    #[test]
    fn on_a_terminal_a_step_that_ends_replaces_its_running_line() {
        let mut v = View::new(true);
        let mut shown = v.feed(b"  \x1b[36m...\x1b[0m clock\n");
        shown += &v.feed(b"  \x1b[32m\xe2\x9c\x93\x1b[0m clock (31s)\n      it was 11 s behind\n");
        shown += &v.end();
        assert_eq!(
            shown,
            "  \x1b[36m...\x1b[0m clock\r\x1b[K  \x1b[32m✓\x1b[0m clock (31s)\n      it was 11 s behind\n"
        );
    }

    #[test]
    fn a_step_that_says_something_keeps_its_running_line() {
        let mut v = View::new(true);
        let shown = v.feed(
            b"  ... drain runners\n      waiting for a/b #1: test\n  ok drain runners (60s)\n",
        ) + &v.end();
        assert_eq!(
            shown,
            "  ... drain runners\n      waiting for a/b #1: test\n  ok drain runners (60s)\n"
        );
    }

    #[test]
    fn a_line_split_across_reads_and_another_step_are_kept() {
        let mut v = View::new(true);
        let shown = v.feed(b"  ... clo") + &v.feed(b"ck\n  ok clockwork\n") + &v.end();
        assert_eq!(shown, "  ... clock\n  ok clockwork\n", "not the same step");
    }

    #[test]
    fn a_long_line_is_wrapped_to_the_terminal_indented_as_it_began() {
        let mut v = View::new(true);
        v.width = 40;
        let shown =
            v.feed(b"      still waiting after 5 min for 3 job(s): a/b #1, a/b #2, a/b #3\n");
        for l in shown.lines() {
            assert!(l.len() <= 40 && l.starts_with("      "), "{shown}");
        }
        assert!(shown.lines().count() > 1);
    }

    #[test]
    fn elsewhere_every_line_stays() {
        let mut v = View::new(false);
        let shown = v.feed(b"  ... clock\n  ok clock\n") + &v.end();
        assert_eq!(shown, "  ... clock\n  ok clock\n");
    }
}
