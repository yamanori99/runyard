//! `runyard host update` (what host/run-update.sh runs) with stand-in systemd-run, systemctl,
//! journalctl and bootstrap (testkit): the update runs detached, its output is shown, its exit
//! code is passed on, and ending the view (Ctrl-C, lost connection) does not end it. The
//! stand-in systemd-run expands variables in the command line as systemd does.

use std::process::Child;
use std::thread::sleep;
use std::time::Duration;
use testkit::{Run, Sandbox};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");
const UNITS: &str =
    "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\nrunyard-runner@o.r.3.service\n";

struct U(Sandbox);

impl U {
    fn new(name: &str) -> U {
        let mut s = Sandbox::new(
            &format!("run-update-{name}"),
            &["systemd-run", "systemctl", "journalctl", "bootstrap"],
        );
        s.set("unit-mode", "");
        s.set("enabled", UNITS);
        s.set("active", UNITS);
        let journal =
            "runyard-update.service: Main process exited, code=exited, status=1/FAILURE\n";
        s.set("journal-runyard-update", journal);
        s.set("journal-runyard-update.service", journal);
        for (k, v) in [
            ("RUNYARD_LOCK", "bootstrap.pid"),
            ("RUNYARD_UPDATE_BOOTSTRAP", "bin/bootstrap"),
            ("RUNYARD_UPDATE_OUT", "log/update.out"),
            ("RUNYARD_UPDATE_RESULT", "state/result"),
            ("RUNYARD_DRAIN_DIR", "state/maintenance"),
            ("RUNYARD_DRAIN_LEGACY_DIR", "run"),
            ("RUNYARD_RECORDS", "records"),
        ] {
            let p = s.s(v);
            s.setenv(k, &p);
        }
        // the root-owned records name the runner units (a template's instances are not unit files)
        for k in ["o.r.1", "o.r.2", "o.r.3"] {
            s.set(
                &format!("records/{k}.unit"),
                &format!("runyard-runner@{k}.service\n"),
            );
        }
        U(s)
    }
    fn update(&self, args: &[&str], extra: &[(&str, &str)]) -> Run {
        let mut a = vec!["host", "update"];
        a.extend_from_slice(args);
        self.0.run(BIN, &a, extra)
    }
    fn update_bg(&self, args: &[&str], extra: &[(&str, &str)], out: &str) -> Child {
        let mut a = vec!["host", "update"];
        a.extend_from_slice(args);
        self.0.spawn(BIN, &a, extra, out)
    }
    fn unit_pid(&self) -> i32 {
        self.0.get("unitpid").trim().parse().unwrap_or(0)
    }
    fn unit_alive(&self) -> bool {
        let p = self.unit_pid();
        // SAFETY: signal 0 only checks that the process exists.
        p > 0 && unsafe { libc::kill(p, 0) } == 0
    }
}

impl Drop for U {
    fn drop(&mut self) {
        if self.unit_alive() {
            // SAFETY: the stand-in unit this test started.
            unsafe { libc::kill(self.unit_pid(), libc::SIGKILL) };
        }
    }
}

fn signal(c: &Child, sig: libc::c_int) {
    // SAFETY: a child this test started.
    unsafe { libc::kill(c.id() as i32, sig) };
}

fn code(c: &mut Child) -> i32 {
    match c.wait() {
        Ok(s) => s.code().unwrap_or(-1),
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn the_entry_script_builds_then_runs_host_update() {
    let u = U::new("shim");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/host/run-update.sh");
    let text = std::fs::read_to_string(script).unwrap_or_default();
    u.0.set("shim/run-update.sh", &text);
    testkit::fake_bin(u.0.t.path(), &["echo-args"]);
    // install-cli.sh is run by bash; its stand-in prints the path of the "built" program last
    u.0.set(
        "shim/install-cli.sh",
        &format!("echo building...\necho {}\n", u.0.s("bin/echo-args")),
    );
    let r =
        u.0.run("bash", &[&u.0.s("shim/run-update.sh"), "--force"], &[]);
    assert_eq!(r.out.trim(), "ran: host update --force", "{}", r.out);
}

#[test]
fn a_normal_run_shows_the_output_and_passes_the_exit_code() {
    let u = U::new("normal");
    let r = u.update(&["--color", "--force", "--drain-timeout", "600"], &[]);
    assert!(r.ok(), "{}", r.out);
    assert!(
        r.out
            .contains("step one (args: --force --drain-timeout 600) color=1")
            && r.out.contains("step two"),
        "{}",
        r.out
    );
    assert!(
        u.0.get("unitcmd")
            .contains("bootstrap --force --drain-timeout 600"),
        "{}",
        u.0.get("unitcmd")
    );
    assert!(
        !u.0.get("unitargv").contains('$'),
        "the unit command line has a dollar sign for systemd to expand"
    );
    assert!(u.0.get("sdargs").contains("--setenv=HOME=/root"));

    let r = u.update(&["--drain-timeout=${x}"], &[]);
    assert!(r.code == 1 && r.out.contains("dollar sign"), "{}", r.out);

    let r = u.update(&[], &[("EXIT_CODE", "7")]);
    assert_eq!(r.code, 7, "{}", r.out);
}

fn view_ended_by(sig: libc::c_int, name: &str) {
    let u = U::new(name);
    let mut v = u.update_bg(&[], &[("STEP_SECONDS", "3")], "view");
    sleep(Duration::from_secs(1));
    signal(&v, sig);
    let rc = code(&mut v);
    let view = u.0.get("view");
    assert!(
        rc == 130 && view.contains("the update continues"),
        "{rc}: {view}"
    );
    assert!(
        u.unit_alive() && !u.0.exists("finished"),
        "the update did not go on"
    );
    let r = u.update(&["--follow"], &[]);
    assert!(
        r.ok()
            && r.out.contains("step one")
            && r.out.contains("step two")
            && u.0.exists("finished"),
        "--follow: {}",
        r.out
    );
}

#[test]
fn ctrl_c_ends_the_view_not_the_update() {
    view_ended_by(libc::SIGINT, "int");
}

#[test]
fn a_hangup_ends_the_view_not_the_update() {
    view_ended_by(libc::SIGHUP, "hup");
}

#[test]
fn a_second_update_shows_the_running_one() {
    let u = U::new("second");
    let mut first = u.update_bg(&[], &[("STEP_SECONDS", "2")], "view");
    sleep(Duration::from_millis(700));
    let pid = u.unit_pid();
    let r = u.update(&[], &[]);
    let _ = code(&mut first);
    assert!(
        r.ok() && r.out.contains("already running") && u.unit_pid() == pid,
        "{}",
        r.out
    );
}

#[test]
fn cancel_stops_the_update_and_follow_shows_the_last_result() {
    let u = U::new("cancel");
    let mut v = u.update_bg(&[], &[("STEP_SECONDS", "30")], "view");
    sleep(Duration::from_secs(1));
    let r = u.update(&["--cancel"], &[]);
    let vrc = code(&mut v);
    assert!(
        r.ok() && r.out.contains("runners started again") && !u.0.exists("finished"),
        "{}",
        r.out
    );
    assert_eq!(vrc, 143, "the first view ends with the update's exit code");
    let r = u.update(&["--cancel"], &[]);
    assert!(r.out.contains("nothing to cancel"), "{}", r.out);
    let r = u.update(&["--follow"], &[]);
    assert!(
        r.out.contains("no update is running") && r.out.contains("exit code 143"),
        "{}",
        r.out
    );
}

#[test]
fn an_update_killed_without_a_result_is_explained() {
    let u = U::new("killed");
    let mut v = u.update_bg(&[], &[("STEP_SECONDS", "30")], "view");
    sleep(Duration::from_secs(1));
    // SAFETY: the stand-in unit this test started.
    unsafe { libc::kill(u.unit_pid(), libc::SIGKILL) };
    let rc = code(&mut v);
    let view = u.0.get("view");
    assert!(
        rc == 1 && view.contains("without recording a result") && view.contains("it was killed"),
        "{rc}: {view}"
    );
    assert!(
        view.contains("every enabled runner service is running") && !view.contains("recover.timer"),
        "{view}"
    );
}

#[test]
fn a_host_left_by_an_interrupted_old_update() {
    // markers in /run, no state directory, no recover timer (as 0.2.0 left a host)
    let u = U::new("old");
    u.0.set("run/maintenance", "draining since 2026-12-11 10:07:00Z\n");
    u.0.set(
        "run/drained",
        "runyard-runner@o.r.1.service\nrunyard-runner@o.r.3.service\n",
    );
    u.0.set("active", "runyard-runner@o.r.2.service\n");
    let r = u.update(&[], &[]);
    assert!(
        r.ok() && r.out.contains("step two") && !u.0.get("state/result").is_empty(),
        "{}",
        r.out
    );
    assert!(!r.out.contains("No such file"), "{}", r.out);

    // same host, and the update does not start at all
    let _ = std::fs::remove_dir_all(u.0.p("state"));
    let _ = std::fs::remove_dir_all(u.0.p("log"));
    let r = u.update(&[], &[("SILENT", "1")]);
    assert!(
        r.code == 1
            && r.out.contains("most likely did not start")
            && r.out.contains("status=1/FAILURE")
            && !r.out.contains("No such file"),
        "{}",
        r.out
    );
    assert!(
        r.out.contains(
            "runner services not running: runyard-runner@o.r.1.service runyard-runner@o.r.3.service"
        ),
        "{}",
        r.out
    );
    assert!(
        !r.out.contains("recover.timer starts")
            && r.out.contains("nothing starts them automatically"),
        "{}",
        r.out
    );
    u.0.set("timer-installed", "");
    let r = u.update(&[], &[("SILENT", "1")]);
    assert!(r.out.contains("runyard-wreck.timer starts"), "{}", r.out);
}
