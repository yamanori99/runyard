//! `runyard host release ...` and `host preflight` in a temporary directory: a new release
//! (program, hook and maintenance entry points, systemd files) is staged without touching the one
//! in use, switched atomically, and rolled back; a program that does not run is refused; the
//! layouts of older versions (plain directories before 0.4, shell releases of 0.4 to 0.6) are
//! taken over; each runner is put into the slice of its repository; pre-flight checks say why they
//! stop.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use testkit::{TempDir, fake_bin, path_with};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

struct Host {
    t: TempDir,
}

struct Run {
    ok: bool,
    out: String,
    err: String,
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

fn write(p: &Path, s: &str) {
    if let Some(d) = p.parent() {
        let _ = fs::create_dir_all(d);
    }
    fs::write(p, s).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
}

impl Host {
    fn new(name: &str) -> Host {
        Host {
            t: TempDir::new(&format!("release-{name}")),
        }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.t.path().join(rel)
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("RUNYARD_TESTING", "1")
            .env("RUNYARD_OPT", self.p("opt"))
            .env("RUNYARD_SYSTEMD_DIR", self.p("systemd"))
            .env("RUNYARD_USR_BIN", self.p("usr/runyard"))
            .env("RUNYARD_RETRY_DELAY", "0");
        c
    }
    fn run(&self, c: &mut Command) -> Run {
        let o = c.output().unwrap_or_else(|e| panic!("{e}"));
        Run {
            ok: o.status.success(),
            out: String::from_utf8_lossy(&o.stdout).trim().to_string(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }
    fn rel(&self, args: &[&str]) -> Run {
        let mut a = vec!["host", "release"];
        a.extend_from_slice(args);
        self.run(&mut self.cmd(&a))
    }
    /// Stage a release whose commit is `marker`, also written into its drop-in.
    fn stage(&self, marker: &str) -> String {
        let r = self.rel(&["stage", marker]);
        assert!(r.ok, "stage {marker}: {}", r.err);
        let conf = self.p(&format!(
            "opt/releases/{}/systemd/runner-hardening.conf",
            r.out
        ));
        let mut text = read(&conf);
        text.push_str(&format!("# marker {marker}\n"));
        write(&conf, &text);
        r.out
    }
    fn marker(&self) -> String {
        read(&self.p("opt/current/commit")).trim().to_string()
    }
    fn dropin(&self) -> String {
        read(&self.p("systemd/actions.runner.x.service.d/runyard.conf"))
            .lines()
            .last()
            .unwrap_or("")
            .to_string()
    }
    fn switch(&self, id: &str) -> Run {
        self.rel(&["switch", id])
    }
}

/// Release ids carry the time to the second; a new one needs a new second.
fn next_second() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

#[test]
fn stage_switch_rollback_and_prune_from_the_layout_before_0_4() {
    let h = Host::new("main");
    // the layout of versions before 0.4: real directories
    write(&h.p("opt/hooks/job-started.sh"), "# marker old");
    write(&h.p("opt/hooks/common.sh"), "old");
    write(&h.p("opt/hooks/job-completed.sh"), "old");
    let _ = fs::create_dir_all(h.p("opt/maintenance"));
    write(
        &h.p("systemd/actions.runner.x.service.d/runyard.conf"),
        "# marker old",
    );

    let a = h.stage("aaaaaaa1111");
    assert_eq!(
        read(&h.p("opt/hooks/job-started.sh")),
        "# marker old",
        "staging changed the hooks in use"
    );
    assert!(!h.p("opt/hooks").is_symlink());
    let ra = h.p(&format!("opt/releases/{a}"));
    assert!(ra.join("bin/runyard").is_file());
    let want = format!(
        "exec {} job-started \"$@\"",
        h.p("opt/current/bin/runyard-clerk").display()
    );
    assert!(
        read(&ra.join("hooks/job-started.sh")).contains(&want),
        "one-line entry point that runs the program under its role's name"
    );
    assert!(ra.join("maintenance/runyard-master.sh").is_file());
    for role in ["runyard-master", "runyard-wreck", "runyard-clerk"] {
        assert_eq!(
            fs::read_link(ra.join("bin").join(role)).ok(),
            Some(std::path::PathBuf::from("runyard")),
            "{role} is a link to the program of the release"
        );
    }

    let r = h.switch(&a);
    assert!(r.ok, "{}", r.err);
    assert!(h.p("opt/hooks").is_symlink() && h.p("opt/maintenance").is_symlink());
    assert_eq!(h.marker(), "aaaaaaa1111");
    assert!(h.p("opt/maintenance/runyard-wreck.sh").is_file());
    assert_eq!(
        h.dropin(),
        "# marker aaaaaaa1111",
        "the drop-in belongs to the same release"
    );
    assert_eq!(
        fs::read(h.p("usr/runyard")).ok(),
        fs::read(ra.join("bin/runyard")).ok(),
        "the command is the release's program"
    );
    assert_eq!(h.rel(&["previous"]).out, "legacy");
    assert_eq!(
        read(&h.p("opt/releases/legacy/hooks/job-started.sh")),
        "# marker old"
    );
    let hidden = fs::read_dir(h.p("opt"))
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(hidden, 0, "no temporary names are left");

    // the runner is put into the slice of its repository
    assert!(
        read(&h.p("systemd/actions.runner.x.service.d/runyard-slice.conf"))
            .contains("Slice=runyard-x.slice"),
        "runner drop-in names its slice"
    );
    assert!(read(&h.p("systemd/runyard-x.slice")).contains("Description=runyard runners x"));

    // a second release, then rollback
    next_second();
    let b = h.stage("bbbbbbb2222");
    assert!(h.switch(&b).ok);
    assert_eq!(h.marker(), "bbbbbbb2222");
    assert_eq!(h.rel(&["previous"]).out, a);
    let back = h.rel(&["rollback"]);
    assert!(back.ok && back.out == a, "{}", back.err);
    assert_eq!(h.marker(), "aaaaaaa1111");
    assert_eq!(
        h.dropin(),
        "# marker aaaaaaa1111",
        "program, entry points and drop-in return together"
    );
    assert!(h.switch(&b).ok);

    // a program that does not run is refused
    let broken = h.p("broken");
    write(&broken, "#!/bin/sh\nexit 1\n");
    let _ = fs::set_permissions(&broken, fs::Permissions::from_mode(0o755));
    let c = h.run(
        h.cmd(&["host", "release", "stage", "ccccccc3333"])
            .env("RUNYARD_TEST_STAGE_BIN", &broken),
    );
    assert!(!c.ok && c.out.is_empty());
    assert!(
        c.err
            .contains("does not answer --version; nothing was changed"),
        "{}",
        c.err
    );
    assert_eq!(h.marker(), "bbbbbbb2222");
    let staging = fs::read_dir(h.p("opt/releases"))
        .map(|d| {
            d.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
        })
        .unwrap_or(false);
    assert!(!staging, "no staging directory is left");
    assert!(!h.switch("no-such-release").ok);
    assert_eq!(h.marker(), "bbbbbbb2222");

    // pruning
    for n in 1..=4 {
        next_second();
        let id = h.stage(&format!("eeeeeee{n}"));
        assert!(h.switch(&id).ok);
    }
    assert!(h.rel(&["prune"]).ok);
    let dirs = fs::read_dir(h.p("opt/releases"))
        .map(|d| d.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0);
    assert!(dirs <= 4, "{dirs} releases kept");
    assert!(
        h.p(&format!("opt/releases/{}", h.rel(&["current"]).out))
            .is_dir()
    );
    assert!(
        h.p(&format!("opt/releases/{}", h.rel(&["previous"]).out))
            .is_dir()
    );
    assert!(!h.p("opt/releases/legacy").exists());
    assert_eq!(h.marker(), "eeeeeee4");
    let syntax = Command::new("sh")
        .arg("-n")
        .arg(h.p("opt/hooks/job-started.sh"))
        .status()
        .is_ok_and(|s| s.success());
    assert!(syntax, "the entry points still work through the links");
}

#[test]
fn a_shell_release_of_0_4_to_0_6_is_taken_over_and_can_be_rolled_back_to() {
    let h = Host::new("shell");
    let old = "opt/releases/20261211T000000Z-d1ce002";
    write(&h.p(&format!("{old}/hooks/job-started.sh")), "# shell hook");
    write(&h.p(&format!("{old}/commit")), "d1ce002\n");
    write(
        &h.p(&format!("{old}/maintenance/runyard-wreck.sh")),
        "# recover",
    );
    write(
        &h.p(&format!("{old}/systemd/runner-hardening.conf")),
        "# marker shell",
    );
    let _ = fs::create_dir_all(h.p(&format!("{old}/lib")));
    let link = |target: &str, at: &str| {
        std::os::unix::fs::symlink(target, h.p(at)).unwrap_or_else(|e| panic!("{e}"));
    };
    link("releases/20261211T000000Z-d1ce002", "opt/current");
    link("current/hooks", "opt/hooks");
    link("current/maintenance", "opt/maintenance");
    write(&h.p("usr/runyard"), "old command");
    next_second();
    let n = h.stage("fffffff7777");
    assert!(h.switch(&n).ok);
    assert_eq!(h.marker(), "fffffff7777");
    assert_eq!(h.rel(&["previous"]).out, "20261211T000000Z-d1ce002");
    assert_eq!(
        fs::read_link(h.p("opt/hooks")).ok(),
        Some(PathBuf::from("current/hooks"))
    );
    assert!(h.rel(&["rollback"]).ok);
    assert_eq!(read(&h.p("opt/hooks/job-started.sh")), "# shell hook");
    assert_eq!(
        fs::read(h.p("usr/runyard")).ok(),
        fs::read(h.p(&format!("opt/releases/{n}/bin/runyard"))).ok(),
        "the command is kept (the shell release has no program)"
    );
}

#[test]
fn preflight_says_why_it_stops() {
    let h = Host::new("preflight");
    let bin = fake_bin(h.t.path(), &["getent", "curl"]);
    let count = h.p("count");
    let pre = |args: &[&str], env: &[(&str, &str)]| {
        let mut a = vec!["host", "preflight"];
        a.extend_from_slice(args);
        let mut c = h.cmd(&a);
        c.env("PATH", path_with(&bin)).env("FAKE_COUNT", &count);
        for (k, v) in env {
            c.env(k, v);
        }
        let _ = fs::write(&count, "");
        let r = h.run(&mut c);
        (
            r.ok,
            format!("{}{}", r.out, r.err),
            read(&count).lines().count(),
        )
    };
    let (ok, out, _) = pre(&["--disk", "/"], &[("RUNYARD_TEST_FREE_MIB", "100")]);
    assert!(
        !ok && out.contains("only 100 MiB free"),
        "low disk space: {out}"
    );
    let (ok, _, _) = pre(&["--disk", "/"], &[("RUNYARD_TEST_FREE_MIB", "9999")]);
    assert!(ok, "enough disk space passes");
    let (ok, out, _) = pre(&["--network", "github.com"], &[("FAKE_DNS", "down")]);
    assert!(
        !ok && out.contains("cannot resolve github.com (DNS)"),
        "{out}"
    );
    let (ok, out, calls) = pre(
        &["--network", "github.com"],
        &[("FAKE_CURL_OK_AFTER", "99")],
    );
    assert!(
        !ok && calls == 3 && out.contains("cannot reach https://github.com/"),
        "unreachable after 3 attempts: {calls} {out}"
    );
    let (ok, _, calls) = pre(&["--network", "github.com"], &[("FAKE_CURL_OK_AFTER", "2")]);
    assert!(ok && calls == 2, "a short glitch is retried: {calls}");
}

#[test]
fn a_release_whose_role_link_points_elsewhere_is_not_switched_to() {
    let h = Host::new("links");
    let a = h.stage("ccccccc3333");
    let link = h.p(&format!("opt/releases/{a}/bin/runyard-master"));
    fs::remove_file(&link).unwrap_or_else(|e| panic!("{e}"));
    std::os::unix::fs::symlink("/bin/sh", &link).unwrap_or_else(|e| panic!("{e}"));
    let r = h.switch(&a);
    assert!(
        !r.ok,
        "switched to a release whose runyard-master is /bin/sh"
    );
    assert!(
        r.err.contains("runyard-master") && r.err.contains("not to runyard"),
        "{}",
        r.err
    );
    assert!(!h.p("opt/current").exists(), "nothing was switched");
}
