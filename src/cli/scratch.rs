//! `runyard scratch`: a throwaway shell (or command) whose HOME, caches and temporary files all
//! live in one directory that is deleted when it exits. For trying things out as the admin user
//! without leaving ~/.julia, ~/.cargo, ~/.cache and the like behind.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const PREFIX: &str = "runyard-scratch.";
const PID_FILE: &str = ".runyard-scratch-pid";

pub struct Options {
    pub base: PathBuf,
    pub keep: bool,
    pub command: Vec<String>,
}

/// Environment pointing every common per-user cache or data location into `dir`.
pub fn scratch_env(dir: &Path, real_home: &Path) -> Vec<(String, String)> {
    let h = dir.join("home");
    let s = |p: PathBuf| p.display().to_string();
    let mut env = vec![
        ("HOME", s(h.clone())),
        ("TMPDIR", s(dir.join("tmp"))),
        ("XDG_CACHE_HOME", s(h.join(".cache"))),
        ("XDG_CONFIG_HOME", s(h.join(".config"))),
        ("XDG_DATA_HOME", s(h.join(".local/share"))),
        ("XDG_STATE_HOME", s(h.join(".local/state"))),
        ("JULIA_DEPOT_PATH", s(h.join(".julia"))),
        ("JULIA_HISTORY", s(h.join(".julia/logs/repl_history.jl"))),
        ("CARGO_HOME", s(h.join(".cargo"))),
        ("RUSTUP_HOME", s(h.join(".rustup"))),
        ("PIP_CACHE_DIR", s(h.join(".cache/pip"))),
        ("UV_CACHE_DIR", s(h.join(".cache/uv"))),
        ("PYTHONUSERBASE", s(h.join(".local"))),
        ("npm_config_cache", s(h.join(".npm"))),
        ("GOPATH", s(h.join("go"))),
        ("GOCACHE", s(h.join(".cache/go-build"))),
        ("GOMODCACHE", s(h.join("go/pkg/mod"))),
        ("GRADLE_USER_HOME", s(h.join(".gradle"))),
        ("CONDA_PKGS_DIRS", s(h.join(".conda/pkgs"))),
        ("RUNYARD_SCRATCH", s(dir.to_path_buf())),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect::<Vec<_>>();
    // Keep an existing juliaup installation usable: juliaup keeps its versions in its own depot.
    let juliaup = real_home.join(".julia/juliaup");
    if juliaup.is_dir() {
        env.push((
            "JULIAUP_DEPOT_PATH".into(),
            real_home.join(".julia").display().to_string(),
        ));
    }
    env
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks for existence.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM: the process exists but belongs to someone else.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Make everything under `dir` writable (Go's module cache is read-only), then delete it.
pub fn remove_tree(dir: &Path) -> std::io::Result<()> {
    fn walk(p: &Path) {
        if let Ok(m) = fs::symlink_metadata(p)
            && m.is_dir()
        {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path());
                }
            }
        }
    }
    walk(dir);
    fs::remove_dir_all(dir)
}

pub fn tree_size(dir: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(dir) else {
        return 0;
    };
    if !m.is_dir() {
        return m.len();
    }
    fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| tree_size(&e.path())).sum())
        .unwrap_or(0)
}

/// Scratch directories of this user left behind by a session that no longer runs.
pub fn stale_dirs(base: &Path, uid: Option<u32>) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(base) else {
        return vec![];
    };
    rd.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(PREFIX))
        .filter(|e| {
            e.metadata()
                .map(|m| m.is_dir() && uid.is_none_or(|u| m.uid() == u))
                .unwrap_or(false)
        })
        .filter(|e| {
            let pid = fs::read_to_string(e.path().join(PID_FILE))
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok());
            !pid.is_some_and(pid_alive)
        })
        .map(|e| e.path())
        .collect()
}

pub fn run(o: &Options) -> Result<i32, String> {
    if crate::sys::is_root() && std::env::var_os("SUDO_USER").is_some() {
        return Err("run scratch as your own user, not with sudo".into());
    }
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    for d in stale_dirs(&o.base, Some(uid)) {
        let size = tree_size(&d);
        match remove_tree(&d) {
            Ok(()) => crate::out::error(&format!(
                "runyard: removed a scratch directory left by an earlier session: {} ({:.0} MiB)",
                d.display(),
                size as f64 / 1048576.0
            )),
            Err(e) => crate::out::error(&format!(
                "runyard: could not remove leftover {}: {e}",
                d.display()
            )),
        }
    }
    let real_home = PathBuf::from(std::env::var("HOME").map_err(|_| "HOME is not set")?);
    let dir = make_dir(&o.base)?;
    fs::write(dir.join(PID_FILE), std::process::id().to_string()).map_err(|e| e.to_string())?;
    for sub in ["home", "tmp"] {
        fs::create_dir_all(dir.join(sub)).map_err(|e| e.to_string())?;
    }
    let env = scratch_env(&dir, &real_home);

    let mut cmd = if let Some((prog, args)) = o.command.split_first() {
        let mut c = Command::new(prog);
        c.args(args);
        c
    } else {
        let rc = dir.join("bashrc");
        fs::write(
            &rc,
            "[ -r /etc/bash.bashrc ] && . /etc/bash.bashrc\nPS1='(scratch) \\u@\\h:\\w\\$ '\ncd \"$HOME\"\n",
        )
        .map_err(|e| e.to_string())?;
        crate::out::error(&format!("runyard: scratch shell in {}", dir.display()));
        crate::out::error(
            "runyard: HOME, JULIA_DEPOT_PATH, XDG_*, CARGO_HOME, PIP_CACHE_DIR, TMPDIR and more point inside it.",
        );
        crate::out::error(&format!(
            "runyard: everything there is deleted when you exit{}.",
            if o.keep { " (not: --keep)" } else { "" }
        ));
        let mut c = Command::new("bash");
        c.arg("--rcfile").arg(&rc).arg("-i");
        c
    };
    cmd.envs(env);

    // While the child runs, this process ignores Ctrl-C and hang-ups so that it is still there to clean up.
    // SAFETY: setting signal dispositions to SIG_IGN is always valid.
    let old: Vec<_> = [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM]
        .iter()
        .map(|&s| (s, unsafe { libc::signal(s, libc::SIG_IGN) }))
        .collect();
    let status = cmd.status();
    for (s, h) in old {
        // SAFETY: restoring the previous disposition.
        unsafe { libc::signal(s, h) };
    }
    let code = match status {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            crate::out::error(&format!(
                "runyard: cannot start {}: {e}",
                o.command.first().map(String::as_str).unwrap_or("bash")
            ));
            127
        }
    };

    if o.keep {
        crate::out::error(&format!(
            "runyard: kept {} (--keep); delete it yourself, or the next scratch session removes it",
            dir.display()
        ));
    } else {
        let size = tree_size(&dir);
        match remove_tree(&dir) {
            Ok(()) => crate::out::error(&format!(
                "runyard: deleted {} ({:.0} MiB)",
                dir.display(),
                size as f64 / 1048576.0
            )),
            Err(e) => {
                crate::out::error(&format!("runyard: could not delete {}: {e}", dir.display()));
                return Ok(if code == 0 { 1 } else { code });
            }
        }
    }
    Ok(code)
}

fn make_dir(base: &Path) -> Result<PathBuf, String> {
    for _ in 0..16 {
        let mut b = [0u8; 6];
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            use std::io::Read;
            let _ = f.read_exact(&mut b);
        }
        let name: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let dir = base.join(format!("{PREFIX}{name}"));
        match fs::create_dir(&dir) {
            Ok(()) => {
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create a scratch directory in {}: {e}",
                    base.display()
                ));
            }
        }
    }
    Err("cannot create a unique scratch directory".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_points_inside() {
        let env = scratch_env(Path::new("/x/s"), Path::new("/nonexistent-home"));
        let get = |k: &str| env.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
        assert_eq!(get("HOME").unwrap(), "/x/s/home");
        assert_eq!(get("JULIA_DEPOT_PATH").unwrap(), "/x/s/home/.julia");
        for (k, v) in &env {
            assert!(
                v.starts_with("/x/s"),
                "{k}={v} escapes the scratch directory"
            );
        }
        assert!(get("JULIAUP_DEPOT_PATH").is_none());
    }

    #[test]
    fn removes_read_only_trees() {
        let d = std::env::temp_dir().join(format!("lr-ro-{}", std::process::id()));
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::write(d.join("a/b/f"), "x").unwrap();
        fs::set_permissions(d.join("a/b"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(d.join("a"), fs::Permissions::from_mode(0o555)).unwrap();
        remove_tree(&d).unwrap();
        assert!(!d.exists());
    }
}
