//! Access to the host: paths (optionally under a fake root, for tests), settings and commands.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const CONF: &str = "/etc/lab-runner/lab-runner.conf";
pub const RECORDS: &str = "/etc/lab-runner/instances";
pub const HOOKS: &str = "/opt/lab-runner/hooks";
pub const DIST: &str = "/opt/lab-runner/dist";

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

/// Settings from lab-runner.conf (KEY=VALUE lines; '#' starts a comment).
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
            .get("LAB_RUNNER_ROOT")
            .cloned()
            .unwrap_or_else(|| "/srv/lab-runner".into())
    }

    pub fn min_free_gib(&self) -> u64 {
        self.values
            .get("LAB_RUNNER_MIN_FREE_GIB")
            .and_then(|v| v.parse().ok())
            .unwrap_or(20)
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
        let c = Conf::parse("# c\nLAB_RUNNER_ROOT=/srv/x\nLAB_RUNNER_MIN_FREE_GIB=\"30\"\n\n");
        assert_eq!(c.runner_root(), "/srv/x");
        assert_eq!(c.min_free_gib(), 30);
        let d = Conf::parse("");
        assert_eq!(d.runner_root(), "/srv/lab-runner");
        assert_eq!(d.min_free_gib(), 20);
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
