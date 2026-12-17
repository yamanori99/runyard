//! `runyard host drain|restore|recover` against the Rust stand-ins for systemctl, journalctl and
//! pgrep (testkit): a busy runner is waited for, an idle one is stopped at once, a timeout forces
//! nothing, --force stops busy runners, restore brings every drained runner back, and the race
//! between "idle" and "stopped" (a job assigned in that moment) neither cuts a job off silently
//! nor leaves a runner frozen. The stand-in systemctl behaves like the first real host's
//! (systemd 259): a stop leaves a frozen unit active and frozen and says nothing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use testkit::{TempDir, fake_bin, path_with};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

struct Host {
    t: TempDir,
    path: String,
}

struct Run {
    ok: bool,
    out: String,
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

impl Host {
    fn new(name: &str) -> Host {
        let t = TempDir::new(&format!("drain-{name}"));
        let bin = fake_bin(t.path(), &["systemctl", "journalctl", "pgrep"]);
        let h = Host {
            path: path_with(&bin),
            t,
        };
        h.set(
            "active",
            "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\n",
        );
        for f in ["busy", "log", "frozen-units"] {
            h.set(f, "");
        }
        h
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.t.path().join(rel)
    }
    fn set(&self, f: &str, text: &str) {
        let p = self.p(f);
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        fs::write(&p, text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    }
    fn get(&self, f: &str) -> String {
        fs::read_to_string(self.p(f)).unwrap_or_default()
    }
    fn lines(&self, f: &str) -> Vec<String> {
        self.get(f).lines().map(String::from).collect()
    }
    fn empty(&self, f: &str) -> bool {
        self.get(f).trim().is_empty()
    }
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        let o = self
            .command(args, env)
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        Run {
            ok: o.status.success(),
            out: format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        }
    }
    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("FAKE", self.t.path())
            .env("PATH", &self.path)
            .env("RUNYARD_TESTING", "1")
            .env("RUNYARD_DRAIN_DIR", self.p("run"))
            .env("RUNYARD_DRAIN_LEGACY_DIR", self.p("legacy"))
            .env("RUNYARD_VAR", self.p("var"))
            .env("RUNYARD_MASTER_LOCK", self.p("balance.lock"))
            .env("RUNYARD_LOCK", self.p("bootstrap.pid"))
            .env("RUNYARD_OS_DIR", self.p("os"))
            .env("RUNYARD_DRAIN_POLL", "0.2")
            .env("RUNYARD_RESTORE_WAIT", "0");
        for (k, v) in env {
            c.env(k, v);
        }
        c
    }
    fn drain(&self, timeout: &str) -> Run {
        self.run(&["host", "drain", "--timeout", timeout], &[])
    }
    /// A drain that is let go on only once it has said `seen`: then `then` runs (the job ends).
    /// Waiting for what the drain says, not for a fixed time, keeps a slow machine from ending
    /// the job before the drain has looked at it.
    fn drain_until(&self, timeout: &str, seen: &str, then: impl FnOnce()) -> Run {
        let out = fs::File::create(self.p("drain-out")).unwrap_or_else(|e| panic!("{e}"));
        let err = out.try_clone().unwrap_or_else(|e| panic!("{e}"));
        let mut c = self
            .command(&["host", "drain", "--timeout", timeout], &[])
            .stdout(out)
            .stderr(err)
            .spawn()
            .unwrap_or_else(|e| panic!("{e}"));
        let until = Instant::now() + Duration::from_secs(60);
        while !self.get("drain-out").contains(seen) {
            if Instant::now() > until || matches!(c.try_wait(), Ok(Some(_))) {
                break;
            }
            thread::sleep(ms(50));
        }
        then();
        let ok = c.wait().map(|s| s.success()).unwrap_or(false);
        Run {
            ok,
            out: self.get("drain-out"),
        }
    }
    fn restore(&self) -> Run {
        self.run(&["host", "restore"], &[])
    }
    /// A job in the runner's log of `unit`: started (no result) or completed with `result`.
    fn job(&self, unit: &str, name: &str, result: Option<&str>) {
        job_at(self.t.path(), unit, name, result);
    }
}

fn job_at(dir: &Path, unit: &str, name: &str, result: Option<&str>) {
    let now = String::from_utf8_lossy(
        &Command::new("date")
            .args(["-u", "+%Y-%m-%d %H:%M:%SZ"])
            .output()
            .map(|o| o.stdout)
            .unwrap_or_default(),
    )
    .trim()
    .to_string();
    let line = match result {
        None => format!("{now}: Running job: {name}\n"),
        Some(r) => format!("{now}: Job {name} completed with result: {r}\n"),
    };
    let p = dir.join(format!("journal-{unit}"));
    let mut text = fs::read_to_string(&p).unwrap_or_default();
    text.push_str(&line);
    let _ = fs::write(&p, text);
}

#[test]
fn idle_runners_are_stopped_and_restored() {
    let h = Host::new("idle");
    assert!(h.drain("5").ok);
    assert!(h.empty("active"), "idle runners are stopped");
    assert!(
        h.get("run/state").starts_with("updating since"),
        "state says updating"
    );
    assert!(
        h.get("log").contains("freeze runyard-runner@o.r.1.service"),
        "frozen before the stop"
    );
    assert!(
        h.empty("frozen-units") && h.empty("run/frozen"),
        "nothing stays frozen"
    );
    assert!(h.restore().ok);
    assert_eq!(h.lines("active").len(), 2, "restore starts both again");
    assert!(
        !h.p("run/state").exists() && !h.p("run/drained").exists(),
        "restore clears the state"
    );
}

#[test]
fn a_busy_runner_is_waited_for_and_the_idle_one_is_stopped_at_once() {
    let h = Host::new("busy");
    h.set("busy", "user-o.r.1\n");
    let r = h.drain_until("10", "waiting for o/r #1", || h.set("busy", ""));
    assert!(h.empty("active"));
    assert!(r.out.contains("waiting for o/r #1"), "{}", r.out);
    assert_eq!(
        r.out.matches("waiting for o/r #1").count(),
        1,
        "said once, not once per poll"
    );
    assert!(
        r.out.contains(
            "stopped runyard-runner@o.r.2.service (idle; it takes no new job during the update)"
        ),
        "{}",
        r.out
    );
    let first_stop = h.lines("log").into_iter().find(|l| l.starts_with("stop "));
    assert_eq!(
        first_stop.as_deref(),
        Some("stop runyard-runner@o.r.2.service"),
        "the idle one is stopped first"
    );
}

#[test]
fn a_job_seen_only_in_the_runners_log_counts_as_busy() {
    let h = Host::new("journal");
    h.job("runyard-runner@o.r.1.service", "build (1)", None);
    let r = h.drain_until("10", "waiting for o/r #1: build (1)", || {
        h.job(
            "runyard-runner@o.r.1.service",
            "build (1)",
            Some("Succeeded"),
        )
    });
    assert!(
        r.out.contains("waiting for o/r #1: build (1)") && r.out.contains("no job is cut off"),
        "the job's name and what the one watching can do: {}",
        r.out
    );
    assert!(h.empty("active"));
}

#[test]
fn a_timeout_forces_nothing() {
    let h = Host::new("timeout");
    h.set("busy", "user-o.r.1\n");
    let r = h.drain("1");
    assert!(!r.ok, "timeout fails");
    assert!(
        h.lines("active")
            .contains(&"runyard-runner@o.r.1.service".to_string()),
        "the busy runner keeps running"
    );
    assert!(
        !h.lines("active")
            .contains(&"runyard-runner@o.r.2.service".to_string()),
        "the idle one was stopped at once"
    );
    assert!(
        r.out.contains("--force"),
        "it says how to proceed: {}",
        r.out
    );
    assert!(h.restore().ok);
    assert_eq!(h.lines("active").len(), 2);
}

#[test]
fn force_stops_a_busy_runner() {
    let h = Host::new("force");
    h.set("busy", "user-o.r.1\n");
    assert!(
        h.run(&["host", "drain", "--timeout", "1", "--force"], &[])
            .ok
    );
    assert!(h.empty("active"));
}

#[test]
fn a_job_announced_while_frozen_is_seen_by_the_second_check() {
    // job 149899093775 on 2026-12-11
    let h = Host::new("race");
    h.set("announce-on-freeze", "runyard-runner@o.r.2.service\n");
    let r = h.drain_until("10", "a job arrived just now; waiting for it", || {
        h.job("runyard-runner@o.r.2.service", "slipped", Some("Succeeded"))
    });
    assert!(
        r.out.contains("a job arrived just now; waiting for it"),
        "{}",
        r.out
    );
    assert!(
        h.get("log").contains("thaw runyard-runner@o.r.2.service"),
        "thawed, not stopped"
    );
    assert!(h.empty("active") && h.empty("run/cancelled") && !r.out.contains("WARNING"));
    assert!(
        h.empty("frozen-units") && h.empty("run/frozen"),
        "nothing stays frozen"
    );
}

#[test]
fn a_job_that_slipped_in_at_the_very_stop_is_reported_and_recorded() {
    let h = Host::new("slip");
    h.set("announce-on-stop", "runyard-runner@o.r.1.service\n");
    let r = h.drain("10");
    assert!(
        r.out
            .contains("WARNING: runyard-runner@o.r.1.service took the job \"slipped\""),
        "{}",
        r.out
    );
    assert!(
        h.get("run/cancelled")
            .contains("runyard-runner@o.r.1.service: slipped")
    );
    let _ = h.restore();
    assert!(
        !h.empty("run/cancelled"),
        "restore keeps that record (status shows it)"
    );
}

#[test]
fn recover_thaws_a_runner_left_frozen_by_a_killed_drain() {
    let h = Host::new("killed");
    h.set("busy", "user-o.r.1\n");
    h.set("frozen-units", "runyard-runner@o.r.1.service\n");
    h.set("run/frozen", "runyard-runner@o.r.1.service\n");
    h.set("run/state", "updating since 2000-01-01 pid 999999 1\n");
    h.set("run/drained", "");
    let _ = h.run(&["host", "wreck"], &[]);
    assert!(h.get("log").contains("thaw runyard-runner@o.r.1.service"));
    assert!(h.empty("frozen-units"));
}

#[test]
fn wreck_starts_runyard_master_when_it_is_not_running() {
    let h = Host::new("master");
    h.set("enabled", "runyard-master.service\n");
    let r = h.run(&["host", "wreck"], &[]);
    assert!(
        h.get("log").contains("start runyard-master.service"),
        "{}\n{}",
        h.get("log"),
        r.out
    );
    assert!(
        r.out.contains("runyard-master.service was not running"),
        "{}",
        r.out
    );
    // running: left alone
    h.set("log", "");
    let _ = h.run(&["host", "wreck"], &[]);
    assert!(!h.get("log").contains("start runyard-master.service"));
}

// ---- frozen units and stops (first real host, systemd 259, 2026-12-11) ----

#[test]
fn every_runner_is_thawed_right_before_its_stop() {
    let h = Host::new("thaw-stop");
    assert!(h.drain("5").ok);
    assert!(!h.get("log").contains("stop-while-frozen"));
    let order: Vec<String> = h
        .lines("log")
        .into_iter()
        .filter(|l| l.ends_with(" runyard-runner@o.r.1.service"))
        .filter_map(|l| l.split(' ').next().map(String::from))
        .collect();
    assert_eq!(order, ["freeze", "thaw", "stop"]);
}

#[test]
fn a_unit_that_is_not_active_is_not_frozen() {
    let h = Host::new("gone");
    h.set(
        "enabled",
        "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\nrunyard-runner@o.r.3.service\n",
    );
    let r = h.drain("5");
    assert!(!h.get("log").contains("freeze runyard-runner@o.r.3.service"));
    assert!(!r.out.contains("could not freeze"), "{}", r.out);
}

#[test]
fn a_stop_that_fails_is_not_reported_as_done() {
    let mut h = Host::new("stop-fails");
    // a wrapper in front of the stand-in refuses to stop runner b
    let real = fake_bin(&h.p("real"), &["systemctl"]).join("systemctl");
    let wrap = h.p("wrap");
    let _ = fs::create_dir_all(&wrap);
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = stop ] && [ \"$2\" = runyard-runner@o.r.2.service ]; then echo \"Job for $2 failed.\" >&2; exit 1; fi\nexec {} \"$@\"\n",
        real.display()
    );
    fs::write(wrap.join("systemctl"), script).unwrap_or_else(|e| panic!("{e}"));
    let _ = fs::set_permissions(
        wrap.join("systemctl"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    );
    h.path = format!("{}:{}", wrap.display(), h.path);
    let r = h.drain("5");
    assert!(!r.ok, "the drain fails: {}", r.out);
    assert!(
        r.out.contains(
            "could not stop runyard-runner@o.r.2.service: it is still active (Job for runyard-runner@o.r.2.service failed.)"
        ),
        "{}",
        r.out
    );
    assert!(!r.out.contains("\nstopped runyard-runner@o.r.2.service"));
    assert!(h.empty("frozen-units"), "not left frozen");
    assert!(
        !h.lines("run/drained")
            .contains(&"runyard-runner@o.r.2.service".to_string()),
        "not recorded as stopped"
    );
}

#[test]
fn restore_thaws_a_runner_frozen_by_anything() {
    let h = Host::new("restore-thaw");
    h.set("frozen-units", "runyard-runner@o.r.1.service\n");
    let r = h.restore();
    assert!(
        r.out
            .contains("thawed runyard-runner@o.r.1.service: it was left frozen"),
        "{}",
        r.out
    );
    assert!(h.empty("frozen-units"));
}

#[test]
fn the_recover_timer_thaws_a_frozen_runner_when_no_drain_is_under_way() {
    let h = Host::new("recover-thaw");
    h.set("frozen-units", "runyard-runner@o.r.2.service\n");
    let _ = h.run(&["host", "wreck"], &[]);
    assert!(h.get("log").contains("thaw runyard-runner@o.r.2.service"));
    assert!(h.empty("frozen-units"));
}
