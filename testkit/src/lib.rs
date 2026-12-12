//! Test support of runyard's integration tests.
//!
//! The stand-ins for system programs (systemctl, curl, getent, ...) are one Rust program,
//! `runyard-fake`, which acts as the program it is called as (argv[0]); `fake_bin` builds it once
//! and links it under the names a test asks for. Each stand-in keeps its state in the directory
//! `$FAKE` and behaves as documented in src/bin/runyard-fake.rs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// The built stand-in program. Built with the cargo that runs the tests, into its own target
/// directory (the tests' own build is not locked by it).
pub fn fake_program() -> &'static Path {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let target = root.join("target/testkit");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let st = Command::new(cargo)
            .args([
                "build",
                "--quiet",
                "--package",
                "testkit",
                "--bin",
                "runyard-fake",
            ])
            .arg("--manifest-path")
            .arg(root.join("Cargo.toml"))
            .env("CARGO_TARGET_DIR", &target)
            .status();
        match st {
            Ok(s) if s.success() => target.join("debug/runyard-fake"),
            other => panic!("cannot build runyard-fake: {other:?}"),
        }
    })
}

/// A directory `dir` with the stand-ins `names` (links to runyard-fake), for the front of PATH.
pub fn fake_bin(dir: &Path, names: &[&str]) -> PathBuf {
    let bin = dir.join("bin");
    let _ = fs::create_dir_all(&bin);
    for n in names {
        let link = bin.join(n);
        let _ = fs::remove_file(&link);
        if let Err(e) = std::os::unix::fs::symlink(fake_program(), &link) {
            panic!("cannot link {}: {e}", link.display());
        }
    }
    bin
}

/// PATH with `bin` first.
pub fn path_with(bin: &Path) -> String {
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// A fresh temporary directory, removed when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("runyard-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        if let Err(e) = fs::create_dir_all(&d) {
            panic!("cannot create {}: {e}", d.display());
        }
        TempDir(d)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// What a run of the program gave.
pub struct Run {
    pub code: i32,
    pub out: String,
}

impl Run {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// A sandbox for one test: a temporary directory that is also $FAKE, stand-ins first on PATH,
/// and environment variables every run of the program gets.
pub struct Sandbox {
    pub t: TempDir,
    pub path: String,
    pub env: Vec<(String, String)>,
}

impl Sandbox {
    pub fn new(name: &str, fakes: &[&str]) -> Sandbox {
        let t = TempDir::new(name);
        let bin = fake_bin(t.path(), fakes);
        let path = path_with(&bin);
        Sandbox {
            env: vec![("RUNYARD_TESTING".into(), "1".into())],
            t,
            path,
        }
    }
    pub fn p(&self, rel: &str) -> PathBuf {
        self.t.path().join(rel)
    }
    /// The sandbox path as a string, for settings.
    pub fn s(&self, rel: &str) -> String {
        self.p(rel).to_string_lossy().into_owned()
    }
    /// Write a file in one rename: the fake commands read these files while a test changes
    /// them, and must never see one half-written (an empty state file reads as "inactive").
    pub fn set(&self, rel: &str, text: &str) {
        let p = self.p(rel);
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        let mut tmp = p.clone().into_os_string();
        tmp.push(".new");
        if let Err(e) = fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, &p)) {
            panic!("{}: {e}", p.display());
        }
    }
    pub fn get(&self, rel: &str) -> String {
        fs::read_to_string(self.p(rel)).unwrap_or_default()
    }
    pub fn exists(&self, rel: &str) -> bool {
        self.p(rel).exists()
    }
    pub fn mkdir(&self, rel: &str) {
        let _ = fs::create_dir_all(self.p(rel));
    }
    pub fn setenv(&mut self, k: &str, v: &str) {
        self.env.retain(|(x, _)| x != k);
        self.env.push((k.into(), v.into()));
    }
    /// `bin` with `args`, the sandbox's environment and `extra`, not started yet.
    pub fn command(&self, bin: &str, args: &[&str], extra: &[(&str, &str)]) -> Command {
        let mut c = Command::new(bin);
        c.args(args)
            .env("FAKE", self.t.path())
            .env("PATH", &self.path);
        for (k, v) in &self.env {
            c.env(k, v);
        }
        for (k, v) in extra {
            c.env(k, v);
        }
        c
    }
    /// Start `bin` like `run`, in the background, its output (both streams) going to the
    /// sandbox file `out`.
    pub fn spawn(
        &self,
        bin: &str,
        args: &[&str],
        extra: &[(&str, &str)],
        out: &str,
    ) -> std::process::Child {
        let f = match fs::File::create(self.p(out)) {
            Ok(f) => f,
            Err(e) => panic!("{out}: {e}"),
        };
        let f2 = match f.try_clone() {
            Ok(f) => f,
            Err(e) => panic!("{out}: {e}"),
        };
        match self
            .command(bin, args, extra)
            .stdin(std::process::Stdio::null())
            .stdout(f)
            .stderr(f2)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => panic!("cannot start {bin}: {e}"),
        }
    }
    /// Run `bin` (the program under test) with `args`, the sandbox's environment and `extra`.
    pub fn run(&self, bin: &str, args: &[&str], extra: &[(&str, &str)]) -> Run {
        let mut c = self.command(bin, args, extra);
        let o = match c.output() {
            Ok(o) => o,
            Err(e) => panic!("cannot run {bin}: {e}"),
        };
        Run {
            code: o.status.code().unwrap_or(-1),
            out: format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        }
    }
}
