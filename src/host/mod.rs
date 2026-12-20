//! What runs on the runner host itself, as root or as a runner user: bootstrap and the detached
//! update, the drain, releases, the job hooks, the maintenance timers and OS maintenance. These
//! were bash scripts under host/ until 0.7.0; host/ now keeps only the data they install and the
//! stage-0 builder (host/install-cli.sh), which cannot be Rust because it builds this program.

pub mod clerk;
pub mod clock;
pub mod embedded;
pub mod manifest;
pub mod master;
pub mod netns;
pub mod observe;
pub mod runner;
pub mod scout;
pub mod sync_job;
pub mod update;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// Test mode: only when RUNYARD_TESTING=1 *and* this program does not run from an installed
/// location. A job can set environment variables for the hooks (GITHUB_ENV), so the installed
/// program never takes paths or users from the environment.
pub fn testing() -> bool {
    if std::env::var("RUNYARD_TESTING").as_deref() != Ok("1") {
        return false;
    }
    match std::env::current_exe().and_then(std::fs::canonicalize) {
        Ok(p) => !(p.starts_with("/opt/runyard") || p.starts_with("/usr")),
        Err(_) => false,
    }
}

/// An environment value, honoured only in test mode.
pub fn test_env(var: &str) -> Option<String> {
    if testing() {
        std::env::var(var).ok().filter(|v| !v.is_empty())
    } else {
        None
    }
}

pub fn path_or(var: &str, default: &str) -> PathBuf {
    PathBuf::from(test_env(var).unwrap_or_else(|| default.to_string()))
}

/// Seconds (fractions allowed) from a test-mode variable, or the default.
pub fn secs_or(var: &str, default: f64) -> f64 {
    test_env(var)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Every path the host code uses. Fixed in normal use; tests move them into a temporary directory.
#[derive(Debug, Clone)]
pub struct Paths {
    pub opt: PathBuf,
    pub systemd_dir: PathBuf,
    pub records: PathBuf,
    pub conf: PathBuf,
    pub var_lib: PathBuf,
    pub drain_dir: PathBuf,
    pub legacy_dir: PathBuf,
    pub lock: PathBuf,
    pub log_dir: PathBuf,
    pub update_out: PathBuf,
    pub update_result: PathBuf,
    pub usr_bin: PathBuf,
    pub reboot_required: PathBuf,
    pub os_dir: PathBuf,
    pub master_lock: PathBuf,
}

impl Paths {
    pub fn get() -> Paths {
        let var_lib = path_or("RUNYARD_VAR", "/var/lib/runyard");
        Paths {
            opt: path_or("RUNYARD_OPT", "/opt/runyard"),
            systemd_dir: path_or("RUNYARD_SYSTEMD_DIR", "/etc/systemd/system"),
            records: path_or("RUNYARD_RECORDS", "/etc/runyard/instances"),
            conf: path_or("RUNYARD_CONF", crate::sys::CONF),
            drain_dir: test_env("RUNYARD_DRAIN_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| var_lib.join("maintenance")),
            legacy_dir: path_or("RUNYARD_DRAIN_LEGACY_DIR", "/run/runyard"),
            lock: path_or("RUNYARD_LOCK", "/run/runyard-bootstrap.pid"),
            log_dir: path_or("RUNYARD_LOG_DIR", "/var/log/runyard"),
            update_out: path_or("RUNYARD_UPDATE_OUT", "/var/log/runyard/update.out"),
            update_result: test_env("RUNYARD_UPDATE_RESULT")
                .map(PathBuf::from)
                .unwrap_or_else(|| var_lib.join("update-result")),
            usr_bin: path_or("RUNYARD_USR_BIN", "/usr/local/bin/runyard"),
            reboot_required: path_or("RUNYARD_REBOOT_REQUIRED", "/var/run/reboot-required"),
            // The name of 0.18 and before, so that runyard-master of either version keeps out the
            // other while an update or a rollback replaces one with the other.
            // named before 0.19 (runyard-balance); kept, so that the release before and after an
            // update exclude each other
            master_lock: path_or("RUNYARD_MASTER_LOCK", "/run/runyard-balance.lock"),
            os_dir: test_env("RUNYARD_OS_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| var_lib.join("os-update")),
            var_lib,
        }
    }

    /// Every path below `d`, for unit tests.
    #[cfg(test)]
    pub fn under(d: &std::path::Path) -> Paths {
        let var_lib = d.join("var/lib/runyard");
        Paths {
            opt: d.join("opt/runyard"),
            systemd_dir: d.join("etc/systemd/system"),
            records: d.join("etc/runyard/instances"),
            conf: d.join("etc/runyard/runyard.conf"),
            drain_dir: var_lib.join("maintenance"),
            legacy_dir: d.join("run/runyard"),
            lock: d.join("run/runyard-bootstrap.pid"),
            log_dir: d.join("var/log/runyard"),
            update_out: d.join("var/log/runyard/update.out"),
            update_result: var_lib.join("update-result"),
            usr_bin: d.join("usr/local/bin/runyard"),
            reboot_required: d.join("var/run/reboot-required"),
            master_lock: d.join("run/runyard-balance.lock"),
            os_dir: var_lib.join("os-update"),
            var_lib,
        }
    }

    /// The program the hooks, timers and the CLI run: the copy in the release in use.
    pub fn current_bin(&self) -> PathBuf {
        self.opt.join("current/bin/runyard")
    }
}

// ---- signals --------------------------------------------------------------------------------

/// The first of SIGINT, SIGHUP, SIGTERM or SIGPIPE received since `guard_signals`, or 0.
pub static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    let _ = SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
}

/// Catch INT, HUP, TERM and PIPE: the program notices them between steps, in every wait and while
/// a command runs (which it then stops), and ends in an orderly way (runners started again).
pub fn guard_signals() {
    for s in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM, libc::SIGPIPE] {
        // SAFETY: the handler only stores into an atomic, which is async-signal-safe.
        unsafe {
            libc::signal(s, on_signal as *const () as libc::sighandler_t);
        }
    }
}

pub fn interrupted() -> Option<i32> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        s => Some(s),
    }
}

pub fn signal_name(sig: i32) -> &'static str {
    match sig {
        libc::SIGINT => "INT",
        libc::SIGHUP => "HUP",
        libc::SIGTERM => "TERM",
        libc::SIGPIPE => "PIPE",
        _ => "?",
    }
}

/// Sleep, but wake up early on a signal. False if a signal came.
pub fn nap(secs: f64) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
    loop {
        if interrupted().is_some() {
            return false;
        }
        let now = Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(50)));
    }
}

/// Seconds since boot: waits are measured with this, not the wall clock, which the clock check
/// may step meanwhile.
pub fn uptime() -> f64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|t| t.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0)
}

// ---- output ---------------------------------------------------------------------------------

/// This process writes events (JSON lines) for the machine that runs sync, not text.
static EVENTS: AtomicBool = AtomicBool::new(false);

pub fn write_events() {
    EVENTS.store(true, Ordering::SeqCst);
}

pub fn writes_events() -> bool {
    EVENTS.load(Ordering::SeqCst)
}

/// This output is laid out on the machine that asked over SSH (doctor and status --events):
/// the commands it suggests are the ones run there.
static FROM_MACHINE: AtomicBool = AtomicBool::new(false);

pub fn read_from_machine() {
    FROM_MACHINE.store(true, Ordering::SeqCst);
}

/// A runyard command for this host (`start x`, `remove x --purge`), as the person reading it
/// runs it: from their own machine with --host and this host's name when the output is laid out
/// there, else on the host with sudo.
pub fn fix_cmd(args: &str) -> String {
    if FROM_MACHINE.load(Ordering::SeqCst) {
        on_machine(args)
    } else {
        format!("sudo runyard {args}")
    }
}

/// A runyard command that runs from your own machine only (`init`, `token set`), for this host.
pub fn on_machine(args: &str) -> String {
    format!("runyard {args} --host {}", hostname())
}

/// An event, or for a person its line.
pub fn tell(e: crate::report::Event) {
    if writes_events() {
        crate::report::Report::json_stdout().emit(e);
    } else {
        let mut buf: Vec<u8> = vec![];
        {
            let mut r = crate::report::Report::new(
                crate::report::Form::Human { verbose: true },
                crate::ui::Style::detect(),
                0,
                Box::new(&mut buf),
            );
            r.emit(e);
        }
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(&buf);
        let _ = o.flush();
    }
}

/// Print a line; a terminal that has gone away is not an error (the log keeps everything).
/// Writing events, the line is a step's own output (and an empty one is left out).
pub fn say(s: &str) {
    if writes_events() {
        if !s.trim().is_empty() {
            tell(crate::report::Event::Output { text: s.into() });
        }
        return;
    }
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{s}");
    let _ = o.flush();
}

/// Where a part of the host code writes its lines: a step of the bootstrap (log file and maybe
/// the terminal) or plain standard output.
pub trait Out {
    fn line(&mut self, s: &str);
    /// A short line shown under the step's result.
    fn note(&mut self, s: &str) {
        self.line(&format!("note: {s}"));
    }
}

pub struct Stdout;
impl Out for Stdout {
    fn line(&mut self, s: &str) {
        say(s);
    }
}

/// Collects lines (for tests and for output that is shown later).
#[derive(Default)]
pub struct Lines(pub Vec<String>);
impl Out for Lines {
    fn line(&mut self, s: &str) {
        self.0.push(s.to_string());
    }
}

// ---- commands -------------------------------------------------------------------------------

pub const SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Run a command to its end, its standard output and error line by line into `out`. The command
/// runs in its own process group; on a signal the whole group is stopped (TERM, then KILL after
/// 10 s) and an error says so.
pub fn run(cmd: &mut Command, out: &mut dyn Out) -> Result<ExitStatus, String> {
    use std::io::{BufRead, BufReader};
    use std::os::fd::OwnedFd;
    use std::os::unix::process::CommandExt;
    let name = cmd.get_program().to_string_lossy().into_owned();
    // Close-on-exec on both ends, so only the command gets the write end.
    let (r, w) = std::io::pipe().map_err(|e| format!("cannot create a pipe: {e}"))?;
    let (r, w) = (OwnedFd::from(r), OwnedFd::from(w));
    let w2 = w.try_clone().map_err(|e| e.to_string())?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(w))
        .stderr(Stdio::from(w2))
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("cannot run {name}: {e}"))?;
    // The command's own ends of the pipe live in the Command; drop them so EOF can come.
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        let f = std::fs::File::from(r);
        for line in BufReader::new(f).split(b'\n').map_while(Result::ok) {
            if tx
                .send(String::from_utf8_lossy(&line).into_owned())
                .is_err()
            {
                break;
            }
        }
    });
    let pid = child.id() as i32;
    let mut killed_at: Option<Instant> = None;
    let status = loop {
        while let Ok(l) = rx.recv_timeout(Duration::from_millis(50)) {
            out.line(&l);
        }
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if interrupted().is_some() {
            match killed_at {
                None => {
                    // SAFETY: signals the process group of a child we started.
                    unsafe { libc::kill(-pid, libc::SIGTERM) };
                    killed_at = Some(Instant::now());
                }
                Some(t) if t.elapsed() > Duration::from_secs(10) => {
                    // SAFETY: as above.
                    unsafe { libc::kill(-pid, libc::SIGKILL) };
                }
                _ => {}
            }
        }
    };
    // Leftover members of the group (background children) still hold the pipe: end them.
    if killed_at.is_some() {
        // SAFETY: as above.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = reader.join();
    while let Ok(l) = rx.try_recv() {
        out.line(&l);
    }
    if let Some(sig) = interrupted() {
        return Err(format!("{name} stopped: SIG{} received", signal_name(sig)));
    }
    Ok(status)
}

/// `run`, and an error unless the command succeeded.
pub fn run_ok(cmd: &mut Command, out: &mut dyn Out) -> Result<(), String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let st = run(cmd, out)?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("{name} failed ({st})"))
    }
}

pub fn cmd(prog: &str, args: &[&str]) -> Command {
    let mut c = Command::new(prog);
    c.args(args);
    c
}

/// Run until it succeeds, at most `tries` times, doubling the delay (downloads, apt update).
pub fn retry(
    tries: u32,
    first_delay: f64,
    out: &mut dyn Out,
    mut make: impl FnMut() -> Command,
) -> Result<(), String> {
    let mut delay = first_delay;
    for n in 1..=tries {
        let mut c = make();
        let what = format!(
            "{} {}",
            c.get_program().to_string_lossy(),
            c.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        );
        match run(&mut c, out) {
            Ok(st) if st.success() => return Ok(()),
            Ok(_) if n < tries => {
                out.line(&format!(
                    "attempt {n} of {tries} failed: {what}; trying again in {delay} s"
                ));
                if !nap(delay) {
                    return Err("interrupted".into());
                }
                delay *= 2.0;
            }
            Ok(_) => return Err(format!("gave up after {n} attempt(s): {what}")),
            Err(e) => return Err(e),
        }
    }
    Err("gave up: no attempt allowed (tries = 0)".into())
}

// ---- files ----------------------------------------------------------------------------------

/// Write a file through a temporary name and one rename, with the given mode.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = path.parent().unwrap_or(Path::new("/"));
    let tmp = dir.join(format!(
        ".{}.new.{}",
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// `install -d -m MODE`: create the directory (and parents) and set its mode.
pub fn mkdir_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

pub fn now_utc(fmt: &str) -> String {
    let t = crate::host::unix_now();
    format_time(t, fmt)
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Format a Unix time in UTC: %Y %m %d %H %M %S are replaced.
pub fn format_time(t: i64, fmt: &str) -> String {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    fmt.replace("%Y", &format!("{y:04}"))
        .replace("%m", &format!("{m:02}"))
        .replace("%d", &format!("{d:02}"))
        .replace("%H", &format!("{:02}", secs / 3600))
        .replace("%M", &format!("{:02}", secs % 3600 / 60))
        .replace("%S", &format!("{:02}", secs % 60))
}

/// Days since 1970-01-01 to (year, month, day) (Howard Hinnant's algorithm).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Start time of a process (clock ticks since boot, field 22 of /proc/<pid>/stat). With the PID
/// it names one process: a PID reused later by another process has another start time.
pub fn proc_start(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(") ")? + 2..];
    rest.split_whitespace().nth(19).map(String::from)
}

pub fn proc_cmdline(pid: u32) -> Option<Vec<String>> {
    let b = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        b.split(|c| *c == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect(),
    )
}

/// Is this command line one of the processes that own the drain state: the update (`runyard
/// host bootstrap`, or bootstrap.sh of versions before 0.7.0) or OS maintenance? Tests may name
/// another program.
pub fn is_owner_cmdline(args: &[String]) -> bool {
    if let Some(m) = test_env("RUNYARD_DRAIN_OWNER_MATCH") {
        return args.join(" ").contains(&m);
    }
    args.iter().any(|a| a.ends_with("bootstrap.sh"))
        || args
            .windows(2)
            .any(|w| matches!(w, [h, s] if h == "host" && (s == "bootstrap" || s == "os-update")))
}

/// Process PID exists, started at START (if given), and is an owner (see is_owner_cmdline).
pub fn owner_alive(pid: &str, start: Option<&str>) -> bool {
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    if let Some(s) = start
        && !s.is_empty()
        && proc_start(pid).as_deref() != Some(s)
    {
        return false;
    }
    proc_cmdline(pid).is_some_and(|a| is_owner_cmdline(&a))
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into our buffer.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r != 0 {
        return "this-host".into();
    }
    let name = buf.split(|c| *c == 0).next().unwrap_or_default();
    let h = String::from_utf8_lossy(name).into_owned();
    h.split('.').next().unwrap_or(&h).to_string()
}

/// Is unattended-upgrades installing something now? Its resident helper
/// (`unattended-upgrade-shutdown --wait-for-signal`) runs all the time and has the same truncated
/// process name (`unattended-upgr`), so the name alone says nothing: the command line of a run is
/// `/usr/bin/python3 /usr/bin/unattended-upgrade`.
pub fn unattended_upgrade_running() -> bool {
    crate::sys::capture("pgrep", &["-f", "bin/unattended-upgrade( |$)"]).ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(format_time(0, "%Y-%m-%d %H:%M:%S"), "1970-01-01 00:00:00");
        assert_eq!(
            format_time(1_797_000_000, "%Y-%m-%dT%H:%M:%SZ"),
            "2026-12-11T14:40:00Z"
        );
        assert_eq!(civil_from_days(20433), (2025, 12, 11));
    }

    #[test]
    fn owners() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(is_owner_cmdline(&v(
            "bash /opt/runyard/src/host/bootstrap.sh --force"
        )));
        assert!(is_owner_cmdline(&v(
            "/opt/runyard/build/runyard host bootstrap"
        )));
        assert!(is_owner_cmdline(&v(
            "/opt/runyard/current/bin/runyard host os-update"
        )));
        assert!(!is_owner_cmdline(&v("runyard host wreck")));
        assert!(!is_owner_cmdline(&v("vim bootstrap")));
    }
}
