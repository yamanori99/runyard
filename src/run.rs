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

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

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
    pub fn ssh_with_agent(host: &str, remote: &str) -> Result<Captured, String> {
        Captured::ssh_with(&["-A"], host, remote)
    }

    fn ssh_with(extra: &[&str], host: &str, remote: &str) -> Result<Captured, String> {
        Captured::ssh_connecting(extra, host, remote, 10)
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
        let c = Captured::ssh_unchecked(&[], host, &format!("sudo -k -S -p '' {remote}"), 10);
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

/// A session kept open on a host until this is dropped. When the last session of a user ends,
/// systemd-logind deletes the user's files in /dev/shm some seconds later (RemoveIPC): what was
/// put there for a later command stays only while a session is held.
pub struct Held(std::process::Child);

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
            Ok(1) => Ok(held),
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
        cmd.args(["-t", "-o", "LogLevel=ERROR", "--", host, remote]);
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
