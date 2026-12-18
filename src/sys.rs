//! Access to the host: paths (optionally under a fake root, for tests), settings and commands.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const CONF: &str = "/etc/runyard/runyard.conf";
pub const RECORDS: &str = "/etc/runyard/instances";
pub const HOOKS: &str = "/opt/runyard/hooks";
pub const DIST: &str = "/opt/runyard/dist";

/// Paths on the host. `root` is "/" in normal use; tests point it at a temporary directory.
#[derive(Debug, Clone)]
pub struct Host {
    pub root: PathBuf,
}

impl Host {
    pub fn new(root: Option<PathBuf>) -> Host {
        Host {
            root: root.unwrap_or_else(|| PathBuf::from("/")),
        }
    }

    pub fn is_fake(&self) -> bool {
        self.root != Path::new("/")
    }

    /// Map an absolute host path into the (possibly fake) root.
    pub fn p(&self, abs: impl AsRef<Path>) -> PathBuf {
        let abs = abs.as_ref();
        self.root.join(abs.strip_prefix("/").unwrap_or(abs))
    }

    pub fn conf(&self) -> Result<Conf, String> {
        let path = self.p(CONF);
        let text = fs::read_to_string(&path).map_err(|e| {
            format!(
                "cannot read {}: {e} (has host/bootstrap.sh been run?)",
                path.display()
            )
        })?;
        Ok(Conf::parse(&text))
    }
}

/// Settings from runyard.conf (KEY=VALUE lines; '#' starts a comment).
#[derive(Debug, Clone, Default)]
pub struct Conf {
    pub values: BTreeMap<String, String>,
}

impl Conf {
    pub fn parse(text: &str) -> Conf {
        let mut values = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                values.insert(k.trim().to_string(), v.to_string());
            }
        }
        Conf { values }
    }

    pub fn runner_root(&self) -> String {
        self.values
            .get("RUNYARD_ROOT")
            .cloned()
            .unwrap_or_else(|| "/srv/runyard".into())
    }

    /// The free disk space (GiB) a job needs to start (`min-free-gib`): the number set, or
    /// with auto (also: not set, or a value that does not read) a tenth of the file system the
    /// runners work on, whose size in bytes is `fs_total` (runyard_scheduler::disk).
    pub fn min_free_gib(&self, fs_total: Option<u64>) -> u64 {
        let set = self
            .values
            .get("RUNYARD_MIN_FREE_GIB")
            .and_then(|v| v.trim().parse().ok());
        runyard_scheduler::disk::min_free_gib(set, fs_total)
    }

    /// [`Conf::min_free_gib`] for the file system of `path` on this machine.
    pub fn min_free_gib_at(&self, path: &Path) -> u64 {
        self.min_free_gib(disk_space(path).map(|(_, total)| total))
    }

    /// Is `min-free-gib` worked out from the disk (auto, or not set)?
    pub fn min_free_is_auto(&self) -> bool {
        self.values
            .get("RUNYARD_MIN_FREE_GIB")
            .is_none_or(|v| v.trim().parse::<u64>().is_err())
    }
}

/// Output of a finished command.
pub struct Out {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run a command and capture its output. A command that cannot be started counts as failed.
pub fn capture(prog: &str, args: &[&str]) -> Out {
    match Command::new(prog).args(args).stdin(Stdio::null()).output() {
        Ok(o) => Out {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Err(e) => Out {
            ok: false,
            stdout: String::new(),
            stderr: format!("cannot run {prog}: {e}"),
        },
    }
}

/// `capture`, but given up after `limit`: the program is killed and the result says so. For
/// calls in a loop that must go on (runyard-master's watchdog), where the program waits on
/// something else (systemd-run --wait).
pub fn capture_for(prog: &str, args: &[&str], limit: std::time::Duration) -> Out {
    use std::io::Read;
    let mut child = match Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return Out {
                ok: false,
                stdout: String::new(),
                stderr: format!("cannot run {prog}: {e}"),
            };
        }
    };
    // read both pipes beside the wait, so that a full pipe does not hold the program up
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let end = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if std::time::Instant::now() < end => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    match status {
        Some(st) => Out {
            ok: st.success(),
            stdout,
            stderr,
        },
        None => Out {
            ok: false,
            stdout,
            stderr: format!(
                "{prog} did not end within {} s and was stopped{}",
                limit.as_secs(),
                if stderr.trim().is_empty() {
                    String::new()
                } else {
                    format!(" ({})", stderr.trim())
                }
            ),
        },
    }
}

pub fn have(prog: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|d| d.join(prog).is_file()))
        .unwrap_or(false)
}

pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Free and total bytes of the file system holding `path`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs writes into a zeroed struct we own; c is a valid NUL-terminated string.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return None;
        }
        let frsize = s.f_frsize as u64;
        Some((s.f_bavail as u64 * frsize, s.f_blocks as u64 * frsize))
    }
}

/// The bytes in use on the file system of `path`, as `df` counts them (blocks not free); the
/// blocks that ext4 keeps for root count as free here, not as used.
pub fn disk_used(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs writes into a zeroed struct we own; c is a valid NUL-terminated string.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return None;
        }
        Some((s.f_blocks as u64).saturating_sub(s.f_bfree as u64) * s.f_frsize as u64)
    }
}

pub fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

/// MemAvailable and MemTotal from /proc/meminfo, in bytes.
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let get = |key: &str| {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .map(|kib| kib * 1024)
    };
    Some((get("MemAvailable:")?, get("MemTotal:")?))
}

/// `KEY=value` lines (systemctl show, os-release) into a map.
pub fn parse_kv(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf_parsing() {
        let c = Conf::parse("# c\nRUNYARD_ROOT=/srv/x\nRUNYARD_MIN_FREE_GIB=\"30\"\n\n");
        assert_eq!(c.runner_root(), "/srv/x");
        assert_eq!(c.min_free_gib(None), 30);
        assert_eq!(c.min_free_gib(Some(1 << 40)), 30);
        assert!(!c.min_free_is_auto());
        let d = Conf::parse("");
        assert_eq!(d.runner_root(), "/srv/runyard");
        // not set: auto, from the size of the disk (20 when that is not known)
        assert_eq!(d.min_free_gib(None), 20);
        assert_eq!(d.min_free_gib(Some(100 << 30)), 10);
        assert!(d.min_free_is_auto());
        let a = Conf::parse("RUNYARD_MIN_FREE_GIB=auto\n");
        assert_eq!(a.min_free_gib(Some(300 << 30)), 30);
    }

    #[test]
    fn meminfo() {
        let t = "MemTotal:       20000000 kB\nMemFree: 1 kB\nMemAvailable:   10000000 kB\n";
        assert_eq!(
            parse_meminfo(t),
            Some((10_000_000 * 1024, 20_000_000 * 1024))
        );
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn fake_root_paths() {
        let h = Host::new(Some(PathBuf::from("/tmp/x")));
        assert_eq!(h.p("/etc/a"), PathBuf::from("/tmp/x/etc/a"));
        assert!(h.is_fake());
        assert_eq!(Host::new(None).p("/etc/a"), PathBuf::from("/etc/a"));
    }
}

#[cfg(test)]
mod capture_tests {
    use std::time::{Duration, Instant};

    #[test]
    fn a_program_that_does_not_end_is_stopped_at_the_limit() {
        let t = Instant::now();
        let o = super::capture_for("sleep", &["30"], Duration::from_secs(1));
        assert!(!o.ok);
        assert!(o.stderr.contains("did not end within 1 s"), "{}", o.stderr);
        assert!(t.elapsed() < Duration::from_secs(10));
        let o = super::capture_for("echo", &["hi"], Duration::from_secs(10));
        assert!(o.ok);
        assert_eq!(o.stdout, "hi\n");
    }
}
