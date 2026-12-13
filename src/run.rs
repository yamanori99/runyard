//! External commands come in two kinds, and the type says which:
//!
//! - [`Interactive`]: the command has your terminal. Its output goes straight to you and it may
//!   ask you something (sudo's password, ssh-copy-id). Its output is never read here.
//! - [`Captured`]: runyard reads its output. It has no terminal (`ssh -T`) and no input (stdin is
//!   /dev/null, or data that runyard gives it), ssh may not ask for a password or a host key
//!   (`BatchMode=yes`), gh may not prompt, and a command line for the host may use sudo only as
//!   `sudo -n`. So it can fail, but it can never sit waiting for an answer that you cannot see.
//!
//! Anything that needs root and may ask for a password runs as an [`Interactive`] session.
//! `tests/process_rules.rs` checks that ssh and gh are started nowhere else.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, ExitStatus, Output, Stdio};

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
        check_unattended(remote)?;
        let mut cmd = Command::new("ssh");
        cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
            .args(extra)
            .args(["-T", "--", host, remote]);
        Ok(Captured {
            cmd,
            what: "ssh".into(),
        })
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
