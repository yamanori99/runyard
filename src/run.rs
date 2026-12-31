//! External commands come in two kinds, and the type says which:
//!
//! - [`Interactive`]: the command has your terminal. Its output goes straight to you and it may
//!   ask you something (sudo's password, ssh-copy-id). Its output is never read here.
//! - [`Captured`]: runyard reads its output. It has no terminal (`ssh -T`) and no input (stdin is
//!   /dev/null, or data that runyard gives it), ssh may not ask for a password or a host key
//!   (`BatchMode=yes`), gh may not prompt, and a command line for the host may use sudo only as
//!   `sudo -n`. So it can fail, but it can never sit waiting for an answer that you cannot see.
//!
//! A command line for the host may also use `sudo -S`, but only where the password is given with
//! it as its input ([`Captured::sudo`]).
//!
//! Anything that needs root and may ask for a password runs as an [`Interactive`] session.
//! `tests/process_rules.rs` checks that ssh and gh are started nowhere else.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering::SeqCst};
use std::sync::mpsc::Receiver;
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

/// How many seconds ssh may take to connect to a host: a way through a relay or a jump host can
/// take many of them and still work.
const CONNECT_SECS: u64 = 30;

/// A command that runyard reads the output of: it can never wait for input.
pub struct Captured {
    cmd: Command,
    what: String,
}

/// A command with your terminal: its output is yours and it may ask you something.
pub struct Interactive {
    cmd: Command,
    what: String,
}

/// A command line for a host that may run in a [`Captured`] session: every sudo in it is
/// `sudo -n` (fail at once instead of asking for a password).
pub fn check_unattended(remote: &str) -> Result<(), String> {
    let words: Vec<&str> = remote
        .split(|c: char| c.is_whitespace() || ";&|()`$\"'".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w) in words.iter().enumerate() {
        if *w == "sudo" && words.get(i + 1) != Some(&"-n") {
            return Err(format!(
                "internal error: a command whose output is read would run sudo without -n, \
                 which can wait for a password nobody sees: {remote}"
            ));
        }
    }
    Ok(())
}

/// Read a pipe to its end beside the program, so that a full pipe does not hold it up.
fn read_beside(mut pipe: impl std::io::Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

impl Captured {
    /// `ssh -T` to `host`, running `remote`.
    pub fn ssh(host: &str, remote: &str) -> Result<Captured, String> {
        Captured::ssh_with(&[], host, remote)
    }

    /// As [`Captured::ssh`], with your ssh-agent forwarded for this one call.
    /// It connects by itself: a shared [`Connection`] forwards no agent.
    pub fn ssh_with_agent(host: &str, remote: &str) -> Result<Captured, String> {
        check_unattended(remote)?;
        Ok(Captured::ssh_unshared(&["-A"], host, remote, CONNECT_SECS))
    }

    fn ssh_with(extra: &[&str], host: &str, remote: &str) -> Result<Captured, String> {
        Captured::ssh_connecting(extra, host, remote, CONNECT_SECS)
    }

    /// As [`Captured::ssh`], with `limit` for the connection (for [`Captured::output_within`]).
    pub fn ssh_within(host: &str, remote: &str, limit: Duration) -> Result<Captured, String> {
        Captured::ssh_connecting(&[], host, remote, limit.as_secs().max(1))
    }

    fn ssh_connecting(
        extra: &[&str],
        host: &str,
        remote: &str,
        connect_secs: u64,
    ) -> Result<Captured, String> {
        check_unattended(remote)?;
        Ok(Captured::ssh_unchecked(extra, host, remote, connect_secs))
    }

    fn ssh_unchecked(extra: &[&str], host: &str, remote: &str, connect_secs: u64) -> Captured {
        let shared = shared_options(host);
        let mut options: Vec<&str> = shared.iter().map(String::as_str).collect();
        options.extend(extra);
        Captured::ssh_unshared(&options, host, remote, connect_secs)
    }

    fn ssh_unshared(extra: &[&str], host: &str, remote: &str, connect_secs: u64) -> Captured {
        let mut cmd = Command::new("ssh");
        cmd.args(["-o", "BatchMode=yes", "-o"])
            .arg(format!("ConnectTimeout={connect_secs}"))
            .args(extra)
            .args(["-T", "--", host, remote]);
        Captured {
            cmd,
            what: "ssh".into(),
        }
    }

    /// `sudo remote` on `host`, with the password typed here before as its input; None: sudo asks
    /// for none there. The password is on no command line, here or there.
    pub fn sudo(host: &str, remote: &str, password: Option<&Secret>) -> Result<Output, String> {
        let Some(p) = password else {
            return Captured::ssh(host, &format!("sudo -n {remote}"))?.output();
        };
        check_unattended(remote)?;
        let mut line = Secret(String::with_capacity(p.0.len() + 1));
        line.0.push_str(&p.0);
        line.0.push('\n');
        // -k: this password, not one sudo remembers; -p '': no prompt among what is read here
        let c = Captured::ssh_unchecked(
            &[],
            host,
            &format!("sudo -k -S -p '' {remote}"),
            CONNECT_SECS,
        );
        c.output_with_input(line.0.as_bytes())
    }

    /// `gh ARGS`, which may not prompt.
    pub fn gh(args: &[&str]) -> Captured {
        Captured::program("gh", args)
    }

    /// Any other program.
    pub fn program(program: &str, args: &[&str]) -> Captured {
        let mut cmd = Command::new(program);
        cmd.args(args).env("GH_PROMPT_DISABLED", "1");
        Captured {
            cmd,
            what: program.into(),
        }
    }

    /// With an environment variable set for it.
    pub fn env(mut self, key: &str, value: &str) -> Captured {
        self.cmd.env(key, value);
        self
    }

    /// Its output, with no input.
    pub fn output(mut self) -> Result<Output, String> {
        let what = self.what.clone();
        self.cmd
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {what}: {e}"))
    }

    /// Its output, with no input; None if it has not ended within `limit` (it is stopped then).
    pub fn output_within(mut self, limit: Duration) -> Result<Option<Output>, String> {
        let what = self.what.clone();
        let end = Instant::now() + limit;
        let mut child = self
            .cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {what}: {e}"))?;
        let out = child.stdout.take().map(read_beside);
        let err = child.stderr.take().map(read_beside);
        let status = loop {
            match child.try_wait().map_err(|e| format!("{what}: {e}"))? {
                Some(st) => break st,
                None if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(None);
                }
            }
        };
        // Not waited for without a limit: an ssh that stays in the background to share its
        // connection (ControlPersist) keeps the error output open.
        let rest = |p: Option<Receiver<Vec<u8>>>, limit: Duration| {
            p.and_then(|p| p.recv_timeout(limit).ok())
                .unwrap_or_default()
        };
        let left = end.saturating_duration_since(Instant::now());
        let short = Duration::from_millis(200);
        Ok(Some(Output {
            status,
            stdout: rest(out, left.max(short)),
            stderr: rest(err, short),
        }))
    }

    /// Its output, with `input` as its whole input.
    pub fn output_with_input(mut self, input: &[u8]) -> Result<Output, String> {
        let what = self.what.clone();
        let mut child = self
            .cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {what}: {e}"))?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(input).map_err(|e| format!("{what}: {e}"))?;
        }
        child.wait_with_output().map_err(|e| format!("{what}: {e}"))
    }

    /// Whether it succeeds, with its output discarded.
    pub fn succeeds(mut self) -> bool {
        self.cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Each line of its output, as it comes (its errors go to your terminal).
    pub fn each_line(mut self, mut f: impl FnMut(&str)) -> Result<ExitStatus, String> {
        let what = self.what.clone();
        let mut child = self
            .cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("cannot run {what}: {e}"))?;
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                f(line.trim_end_matches('\r'));
            }
        }
        child.wait().map_err(|e| format!("{what}: {e}"))
    }
}

/// A password in memory only: it cannot be printed, and its bytes are overwritten at the end.
pub struct Secret(String);

impl Secret {
    pub fn new(text: String) -> Secret {
        Secret(text)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        for b in &mut bytes {
            // SAFETY: a valid, exclusive reference; volatile, so that it is not optimized away.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

/// The [`Connection`] of a host.
#[derive(Clone)]
struct Shared {
    socket: PathBuf,
    /// The host refuses a session beside [`Held`] (MaxSessions 1): each command must be able to
    /// connect by itself.
    one_session: bool,
}

/// Each host that has a [`Connection`] now.
static SHARED: Mutex<BTreeMap<String, Shared>> = Mutex::new(BTreeMap::new());

fn shared() -> MutexGuard<'static, BTreeMap<String, Shared>> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

/// For an ssh that only opens a session on a [`Connection`]. ssh reads its configuration before
/// it looks at the control socket, so a `Match exec` there would run, and may wait, for every
/// command: it reads none.
const WITHOUT_CONFIG: [&str; 8] = [
    "-F",
    "/dev/null",
    // Never a connection of its own: without the configuration it could go to the wrong place,
    // as the wrong user or past the jump host.
    "-o",
    "ProxyCommand=false",
    // What the system-wide configuration of macOS and Debian sends, which -F leaves out too:
    // runyard on the host chooses its characters by the locale.
    "-o",
    "SendEnv=LANG",
    "-o",
    "SendEnv=LC_*",
];

/// What makes an ssh to `host` use its [`Connection`]; nothing without one. While the connection
/// is there, ssh does not read its configuration ([`WITHOUT_CONFIG`]). When it has ended
/// meanwhile, ssh reads the configuration, finds no one at the socket and connects by itself.
fn shared_options(host: &str) -> Vec<String> {
    let Some(Shared {
        socket,
        one_session,
    }) = shared().get(host).cloned()
    else {
        return vec![];
    };
    let mut options = vec![
        "-o".into(),
        "ControlMaster=no".into(),
        "-o".into(),
        format!("ControlPath={}", socket.display()),
    ];
    if !one_session && UnixStream::connect(&socket).is_ok() {
        options.extend(WITHOUT_CONFIG.map(String::from));
    }
    options
}

/// What a [`Connection`] leaves behind if the program ends without dropping it. Never freed, so
/// that a signal handler can read it at any time.
struct Traces {
    /// The ssh's process, the leader of a group of its own; 0: none.
    group: AtomicI32,
    socket: CString,
    dir: CString,
    cleared: AtomicBool,
    next: AtomicPtr<Traces>,
}

static TRACES: AtomicPtr<Traces> = AtomicPtr::new(std::ptr::null_mut());

impl Traces {
    fn new(dir: CString, socket: CString) -> &'static Traces {
        let t: &'static Traces = Box::leak(Box::new(Traces {
            group: AtomicI32::new(0),
            socket,
            dir,
            cleared: AtomicBool::new(false),
            next: AtomicPtr::new(std::ptr::null_mut()),
        }));
        let _ = TRACES.try_update(SeqCst, SeqCst, |first| {
            t.next.store(first, SeqCst);
            Some(std::ptr::from_ref(t).cast_mut())
        });
        t
    }

    /// Tell the ssh to end (and what it started, such as the ssh of a jump host).
    fn stop(&self) {
        let group = self.group.swap(0, SeqCst);
        if group > 0 {
            // SAFETY: signals the process group of a child that was not waited for yet.
            unsafe {
                libc::kill(-group, libc::SIGTERM);
                libc::kill(-group, libc::SIGCONT);
            }
        }
    }

    fn remove_files(&self) {
        if !self.cleared.swap(true, SeqCst) {
            // SAFETY: valid C strings; the directory was made by this program.
            unsafe {
                libc::unlink(self.socket.as_ptr());
                libc::rmdir(self.dir.as_ptr());
            }
        }
    }
}

/// Ends every [`Connection`], then the program as the signal would have. Only calls that are
/// async-signal-safe.
extern "C" fn end_connections(signal: libc::c_int) {
    let mut at = TRACES.load(SeqCst);
    // SAFETY: null, or a `Traces`, which is never freed.
    while let Some(t) = unsafe { at.as_ref() } {
        t.stop();
        t.remove_files();
        at = t.next.load(SeqCst);
    }
    // SAFETY: the default action, taken once this handler returns.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// One connection to a host, shared by every ssh to it until this is dropped: each of them then
/// only opens a session on it. The ssh that holds it is a child of this program, not one that
/// ssh puts in the background (ControlPersist), which would keep an error output open that is
/// read here.
///
/// sshd allows a number of sessions on a connection at once (MaxSessions, 10 unless set). A sync
/// has two at most: [`Held`] and one command. Where only one is allowed, [`Held::on`] finds out,
/// and the commands beside it connect by themselves.
pub struct Connection {
    host: String,
    child: Child,
    traces: &'static Traces,
}

impl Connection {
    /// From the start of ssh until the connection can be used: connecting and signing in.
    const READY_WITHIN: Duration = Duration::from_secs(2 * CONNECT_SECS);

    /// Connect to `host`. None: ssh ended early, and each command connects by itself, as without
    /// this (it then also says what is wrong). Err: the host did not answer in the time a
    /// command would wait too, so there is no use in trying again.
    pub fn open(host: &str) -> Result<Option<Connection>, String> {
        static HANDLERS: Once = Once::new();
        HANDLERS.call_once(|| {
            for s in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
                // SAFETY: the handler makes only async-signal-safe calls. A signal that is
                // ignored (nohup) or handled already stays so.
                unsafe {
                    let before = libc::signal(
                        s,
                        end_connections as extern "C" fn(libc::c_int) as libc::sighandler_t,
                    );
                    if before != libc::SIG_DFL {
                        libc::signal(s, before);
                    }
                }
            }
        });
        let Some((socket, traces)) = private_socket() else {
            return Ok(None);
        };
        let Some((said, child)) = start_shared(host, &socket) else {
            traces.remove_files();
            return Ok(None);
        };
        traces
            .group
            .store(i32::try_from(child.id()).unwrap_or(0), SeqCst);
        // dropped on each way out below that does not return it
        let mut c = Connection {
            host: host.to_string(),
            child,
            traces,
        };
        let start = Instant::now();
        loop {
            match c.child.try_wait() {
                Ok(None) if socket.exists() => {
                    let one_session = false;
                    shared().insert(
                        host.to_string(),
                        Shared {
                            socket,
                            one_session,
                        },
                    );
                    return Ok(Some(c));
                }
                Ok(None) if start.elapsed() < Self::READY_WITHIN => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    return Err(format!(
                        "no connection within {} s",
                        Self::READY_WITHIN.as_secs()
                    ));
                }
                Ok(Some(_)) => {
                    // it is waited for: its number may belong to another process now
                    c.traces.group.store(0, SeqCst);
                    return ended_early(start.elapsed(), &read_all(&said)).map(|()| None);
                }
                Err(_) => return Ok(None),
            }
        }
    }
}

/// The ssh of a [`Connection`] ended after `waited`, having `said` this.
fn ended_early(waited: Duration, said: &str) -> Result<(), String> {
    if waited < Duration::from_secs(CONNECT_SECS - 1) {
        return Ok(());
    }
    Err(said
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map_or_else(
            || format!("no connection within {CONNECT_SECS} s"),
            str::to_string,
        ))
}

/// A path for a control socket in a new directory that only this user can enter. In /tmp: the
/// path of a socket may have 104 bytes on macOS, where $TMPDIR alone takes half of them.
fn private_socket() -> Option<(PathBuf, &'static Traces)> {
    let mut dir = *b"/tmp/runyard-ssh.XXXXXX\0";
    // SAFETY: a writable, NUL-terminated template; mkdtemp makes the directory with mode 0700.
    if unsafe { libc::mkdtemp(dir.as_mut_ptr().cast()) }.is_null() {
        return None;
    }
    let dir = CString::from_vec_with_nul(dir.to_vec()).ok()?;
    let path = format!("{}/s", dir.to_str().ok()?);
    let traces = Traces::new(dir, CString::new(path.as_str()).ok()?);
    Some((PathBuf::from(path), traces))
}

/// Start the ssh that holds a [`Connection`]. Its errors go to a file without a name, not to a
/// pipe that something it started could keep open.
fn start_shared(host: &str, socket: &Path) -> Option<(std::fs::File, Child)> {
    use std::os::unix::process::CommandExt;
    let file = socket.with_extension("err");
    let said = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .open(&file)
        .ok()?;
    let _ = std::fs::remove_file(&file);
    let child = Command::new("ssh")
        .args(["-M", "-N", "-T", "-o", "BatchMode=yes"])
        .args(["-o", &format!("ConnectTimeout={CONNECT_SECS}")])
        // a connection that is gone is noticed after a minute
        .args(["-o", "ServerAliveInterval=15"])
        .args(["-o", "ServerAliveCountMax=4"])
        // whatever ~/.ssh/config says: not in the background, and no forwarding for the sync
        .args(["-o", "ControlPersist=no"])
        .args(["-o", "ClearAllForwardings=yes"])
        .args(["-o", &format!("ControlPath={}", socket.display())])
        .args(["--", host])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(said.try_clone().ok()?)
        // Ctrl-C reaches this program, which then deletes what it put on the hosts over it
        .process_group(0)
        .spawn()
        .ok()?;
    Some((said, child))
}

fn read_all(file: &std::fs::File) -> String {
    use std::io::{Read, Seek};
    let (mut file, mut text) = (file, vec![]);
    let _ = file.rewind();
    let _ = file.read_to_end(&mut text);
    String::from_utf8_lossy(&text).into_owned()
}

impl Drop for Connection {
    fn drop(&mut self) {
        shared().remove(&self.host);
        self.traces.stop();
        let end = Instant::now() + Duration::from_secs(2);
        while matches!(self.child.try_wait(), Ok(None)) {
            if Instant::now() > end {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.traces.remove_files();
    }
}

/// A session kept open on a host until this is dropped. When the last session of a user ends,
/// systemd-logind deletes the user's files in /dev/shm some seconds later (RemoveIPC): what was
/// put there for a later command stays only while a session is held.
pub struct Held(Child);

impl Held {
    pub fn on(host: &str) -> Result<Held, String> {
        let mut c = Captured::ssh_with(
            &["-o", "ServerAliveInterval=30"],
            host,
            "echo held; while read -r _; do :; done",
        )?;
        let child = c
            .cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        let mut held = Held(child);
        let mut said = [0u8; 1];
        let n = held
            .0
            .stdout
            .as_mut()
            .map_or(Ok(0), |o| std::io::Read::read(o, &mut said));
        match n {
            Ok(1) => {
                // an ssh without its configuration cannot connect by itself when it is refused
                if shared_options(host).iter().any(|o| o == "-F")
                    && !Captured::ssh(host, "true")?.succeeds()
                    && let Some(s) = shared().get_mut(host)
                {
                    s.one_session = true;
                }
                Ok(held)
            }
            _ => Err(format!("no session could be kept open on {host}")),
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // the session's read ends with the connection
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Interactive {
    /// `ssh -t` to `host`, running `remote`: sudo there can ask for your password.
    pub fn ssh(host: &str, remote: &str) -> Interactive {
        let mut cmd = Command::new("ssh");
        // LogLevel=ERROR: not "Connection to <host> closed." after each command
        cmd.args(["-t", "-o", "LogLevel=ERROR"])
            .args(shared_options(host))
            .args(["--", host, remote]);
        Interactive {
            cmd,
            what: "ssh".into(),
        }
    }

    /// `gh ARGS`, showing its output.
    pub fn gh(args: &[&str]) -> Interactive {
        Interactive::program("gh", args)
    }

    /// Any other program.
    pub fn program(program: &str, args: &[&str]) -> Interactive {
        let mut cmd = Command::new(program);
        cmd.args(args);
        Interactive {
            cmd,
            what: program.into(),
        }
    }

    pub fn status(mut self) -> Result<ExitStatus, String> {
        let what = self.what.clone();
        self.cmd
            .status()
            .map_err(|e| format!("cannot run {what}: {e}"))
    }

    /// Its output in pieces as they come, to `f` (your keys still reach it, its errors your
    /// terminal): over `ssh -t`, a prompt there comes as a piece too.
    pub fn each_piece(mut self, mut f: impl FnMut(&[u8])) -> Result<ExitStatus, String> {
        let what = self.what.clone();
        let mut child = self
            .cmd
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {what}: {e}"))?;
        if let Some(mut out) = child.stdout.take() {
            let mut buf = [0u8; 4096];
            loop {
                match std::io::Read::read(&mut out, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => f(buf.get(..n).unwrap_or_default()),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        child.wait().map_err(|e| format!("{what}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_does_not_end_is_given_up() {
        let within = |script: &str, ms: u64| {
            Captured::program("sh", &["-c", script])
                .output_within(Duration::from_millis(ms))
                .unwrap()
        };
        assert!(within("sleep 30", 200).is_none());
        let o = within("echo out; echo err >&2; exit 3", 20_000).unwrap();
        assert_eq!(o.status.code(), Some(3));
        assert_eq!((o.stdout, o.stderr), (b"out\n".to_vec(), b"err\n".to_vec()));
        // a child left behind that holds the error output open is not waited for
        let start = Instant::now();
        let o = within("sleep 30 >/dev/null & echo out", 20_000).unwrap();
        assert_eq!(o.stdout, b"out\n");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_host_that_took_all_the_time_to_connect_is_not_tried_again() {
        // a fast end (no such option, no access): each command tries by itself and says why
        assert_eq!(ended_early(Duration::from_secs(2), "refused"), Ok(()));
        let all = Duration::from_secs(CONNECT_SECS);
        assert_eq!(
            ended_early(all, "note\r\nConnection to h timed out\r\n\n"),
            Err("Connection to h timed out".into())
        );
        assert!(ended_early(all, "").is_err());
    }

    #[test]
    fn a_control_socket_has_a_short_path_in_a_private_directory() {
        use std::os::unix::fs::PermissionsExt;
        let (socket, traces) = private_socket().unwrap();
        // ssh binds it under a longer name first (17 bytes more)
        assert!(socket.as_os_str().len() + 17 < 104);
        let dir = socket.parent().unwrap();
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::fs::write(&socket, "").unwrap();
        traces.remove_files();
        assert!(!dir.exists());
    }

    #[test]
    fn only_a_connected_host_is_reached_over_its_connection() {
        let args = |c: &Command| -> Vec<String> {
            c.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let (socket, traces) = private_socket().unwrap();
        let path = format!("ControlPath={}", socket.display());
        let connected = |one_session| {
            let socket = socket.clone();
            shared().insert(
                "connected".into(),
                Shared {
                    socket,
                    one_session,
                },
            );
        };
        let both = || {
            let c = Captured::ssh("connected", "true").unwrap();
            [
                args(&c.cmd),
                args(&Interactive::ssh("connected", "true").cmd),
            ]
        };
        let without_config = |a: &[String]| {
            let options = a.split(|a| a == "--").next().unwrap();
            let has = |o: [&str; 2]| options.windows(2).any(|w| w == o);
            let has = [
                has(["-F", "/dev/null"]),
                has(["-o", "ProxyCommand=false"]),
                has(["-o", "SendEnv=LC_*"]),
            ];
            assert!(has == [true; 3] || has == [false; 3], "{a:?}");
            has[0]
        };
        // no one at the socket: ssh connects by itself, as its configuration says
        connected(false);
        for a in both() {
            assert!(a.contains(&path) && !without_config(&a), "{a:?}");
        }
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for a in both() {
            assert!(a.contains(&path) && without_config(&a), "{a:?}");
        }
        // the agent goes over a connection of its own
        let c = Captured::ssh_with_agent("connected", "true").unwrap();
        assert!(!args(&c.cmd).contains(&path) && !without_config(&args(&c.cmd)));
        // a host that refuses a second session
        connected(true);
        for a in both() {
            assert!(a.contains(&path) && !without_config(&a), "{a:?}");
        }
        drop(listener);
        traces.remove_files();
        shared().remove("connected");
        let c = Captured::ssh("connected", "true").unwrap();
        assert!(!args(&c.cmd).iter().any(|a| a.contains("Control")));
    }

    #[test]
    fn sudo_without_n_is_refused_in_a_captured_command() {
        assert!(check_unattended("sudo runyard status").is_err());
        assert!(check_unattended("cat x && sudo rm y").is_err());
        assert!(check_unattended("if ! sudo install -d x; then :; fi").is_err());
        assert!(check_unattended("x=$(sudo id)").is_err());
        assert!(check_unattended("sudo -n install -d x").is_ok());
        assert!(check_unattended("cat /etc/sudoers.d/x; echo pseudo").is_ok());
        assert!(check_unattended("umask 077 && cat > f").is_ok());
    }

    #[test]
    fn a_captured_ssh_cannot_ask() {
        let c = Captured::ssh("h", "true").unwrap_or_else(|e| panic!("{e}"));
        let args: Vec<String> = c
            .cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]),
            "{args:?}"
        );
        assert!(args.contains(&"-T".to_string()) && !args.contains(&"-t".to_string()));
        assert!(Captured::ssh("h", "sudo reboot").is_err());
    }
}
