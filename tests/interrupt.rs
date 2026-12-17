//! Interrupting an update must never leave runners stopped. `runyard host bootstrap`, limited to
//! its drain, file and restore steps (the file step only naps), runs against stand-in systemctl,
//! journalctl and pgrep (testkit) while a job is busy, and is interrupted in different ways.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::thread::sleep;
use std::time::Duration;
use testkit::{Run, Sandbox};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");
const BOTH: &str = "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\n";

fn host(name: &str) -> Sandbox {
    let mut s = Sandbox::new(
        &format!("interrupt-{name}"),
        &["systemctl", "journalctl", "pgrep"],
    );
    for (k, v) in [
        ("RUNYARD_VAR", "var"),
        ("RUNYARD_DRAIN_DIR", "state"),
        ("RUNYARD_DRAIN_LEGACY_DIR", "legacy"),
        ("RUNYARD_LOCK", "bootstrap.pid"),
        ("RUNYARD_MASTER_LOCK", "balance.lock"),
        ("RUNYARD_OS_DIR", "os"),
        ("RUNYARD_LOG_DIR", "logs"),
        ("RUNYARD_UPDATE_RESULT", "result"),
        ("RUNYARD_RECORDS", "records"),
    ] {
        let p = s.s(v);
        s.setenv(k, &p);
    }
    for (k, v) in [
        ("RUNYARD_TEST_ONLY_STEPS", "drain,files"),
        ("RUNYARD_DRAIN_POLL", "0.2"),
        ("RUNYARD_RESTORE_WAIT", "0"),
    ] {
        s.setenv(k, v);
    }
    s.set("active", BOTH);
    s.set("enabled", BOTH);
    // the root-owned records name the runner units (a template's instances are not unit files)
    for u in BOTH.lines() {
        let key = u
            .trim_start_matches("runyard-runner@")
            .trim_end_matches(".service");
        s.set(&format!("records/{key}.unit"), &format!("{u}\n"));
    }
    for f in ["busy", "log", "frozen-units"] {
        s.set(f, "");
    }
    s.mkdir("var");
    s
}

/// The update as `runyard update` starts it on a host, minus the steps that change the system;
/// the file step naps `files` seconds.
fn bootstrap(s: &Sandbox, files: &str) -> std::process::Command {
    s.command(
        BIN,
        &["host", "bootstrap"],
        &[("RUNYARD_TEST_FAKE_FILES", files)],
    )
}

fn start(s: &Sandbox, files: &str) -> Child {
    s.spawn(
        BIN,
        &["host", "bootstrap"],
        &[("RUNYARD_TEST_FAKE_FILES", files)],
        "out",
    )
}

fn host_run(s: &Sandbox, args: &[&str]) -> Run {
    s.run(BIN, args, &[])
}

fn all_running(s: &Sandbox) -> bool {
    let mut a: Vec<String> = s.get("active").lines().map(String::from).collect();
    a.sort();
    a == [
        "runyard-runner@o.r.1.service",
        "runyard-runner@o.r.2.service",
    ]
}

fn no_state(s: &Sandbox) -> bool {
    !s.exists("state/drained") && !s.exists("state/state")
}

fn running_b(s: &Sandbox) -> bool {
    s.get("active")
        .lines()
        .any(|l| l == "runyard-runner@o.r.2.service")
}

/// Wait (at most 60 s) until `ready` holds: the point a test acts at is a state of the update it
/// can see, not a time, so that a slow machine does not make it act too early.
fn wait_for(s: &Sandbox, what: &str, ready: impl Fn(&Sandbox) -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while !ready(s) {
        if std::time::Instant::now() > until {
            panic!("waited 60 s for {what}; out:\n{}", s.get("out"));
        }
        sleep(Duration::from_millis(50));
    }
}

/// The drain has stopped the idle runner and waits for the busy one's job.
fn bootstrap_log(s: &Sandbox) -> String {
    std::fs::read_dir(s.p("logs"))
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("bootstrap-"))
                .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default()
}

fn drain_waits(s: &Sandbox) -> bool {
    s.get("out").contains("waiting for o/r #1")
}

fn kill(pid: i32, sig: libc::c_int) {
    // SAFETY: a process (group) this test started.
    unsafe { libc::kill(pid, sig) };
}

fn code(c: &mut Child) -> i32 {
    match c.wait() {
        Ok(s) => s.code().unwrap_or(-1),
        Err(e) => panic!("{e}"),
    }
}

/// A `host bootstrap` of this sandbox is still running (its environment names the sandbox).
fn bootstrap_left(s: &Sandbox) -> bool {
    let me = format!("FAKE={}", s.t.path().display());
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    dir.flatten().any(|e| {
        let p = e.path();
        let cmd = std::fs::read(p.join("cmdline")).unwrap_or_default();
        let env = std::fs::read(p.join("environ")).unwrap_or_default();
        let has = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
        has(&cmd, b"host\0bootstrap") && env.split(|b| *b == 0).any(|v| v == me.as_bytes())
    })
}

fn interrupted_while_draining(sig: libc::c_int, name: &str) {
    let s = host(name);
    s.set("busy", "user-o.r.1\n");
    let mut c = start(&s, "0");
    wait_for(&s, "the drain to wait for the job", drain_waits);
    kill(c.id() as i32, sig);
    let rc = code(&mut c);
    s.set("busy", ""); // the job finishes after the interruption
    sleep(Duration::from_secs(1));
    let out = s.get("out");
    assert_ne!(rc, 0, "{out}");
    assert!(all_running(&s), "{}", s.get("active"));
    let log = s.get("log");
    assert!(
        log.lines().last().is_some_and(|l| l.starts_with("start")),
        "a runner was stopped after the interruption: {log}"
    );
    assert!(no_state(&s), "the state is left");
    assert!(
        out.contains(&format!("interrupted by SIG{name} during: drain"))
            && out.contains("online: o/r #2"),
        "{out}"
    );
    assert!(!bootstrap_left(&s), "a drain process is left");
}

#[test]
fn sigint_while_the_drain_waits_for_a_job() {
    interrupted_while_draining(libc::SIGINT, "INT");
}

#[test]
fn sighup_while_the_drain_waits_for_a_job() {
    interrupted_while_draining(libc::SIGHUP, "HUP");
}

#[test]
fn sigterm_while_the_drain_waits_for_a_job() {
    interrupted_while_draining(libc::SIGTERM, "TERM");
}

#[test]
fn sigterm_during_a_later_step() {
    // the runners are already stopped
    let s = host("later");
    let mut c = start(&s, "30");
    // a short step says nothing on a non-terminal until it ends; its log line comes first
    wait_for(&s, "the step after the drain", |s| {
        bootstrap_log(s).contains(". switch to the new release")
    });
    kill(c.id() as i32, libc::SIGTERM);
    let _ = code(&mut c);
    assert!(all_running(&s) && no_state(&s), "{}", s.get("active"));
    assert!(
        s.get("out").contains("during: switch to the new release"),
        "{}",
        s.get("out")
    );
}

#[test]
fn the_terminal_goes_away_while_the_drain_waits() {
    // the output pipe is closed after the first line (`| head -n 1`)
    let s = host("pipe");
    s.set("busy", "user-o.r.1\n");
    let mut c = match bootstrap(&s, "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => panic!("{e}"),
    };
    if let Some(o) = c.stdout.take() {
        let mut first = String::new();
        let _ = BufReader::new(o).read_line(&mut first);
    } // the reading end is closed here
    sleep(Duration::from_millis(2500));
    s.set("busy", "");
    let _ = code(&mut c);
    sleep(Duration::from_millis(500));
    assert!(all_running(&s) && no_state(&s), "{}", s.get("active"));
    let logs = bootstrap_log(&s);
    assert!(logs.contains("bringing the runners back"), "{logs}");
}

#[test]
fn after_kill_9_the_recover_check_brings_the_runners_back() {
    let s = host("kill9");
    s.set("busy", "user-o.r.1\n");
    // idle runners are stopped at once, so b is stopped while a drains
    let mut c = match bootstrap(&s, "0")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => panic!("{e}"),
    };
    wait_for(&s, "b stopped and the drain recorded", |s| {
        !running_b(s) && s.exists("state/drained")
    });
    kill(-(c.id() as i32), libc::SIGKILL);
    let _ = code(&mut c);
    sleep(Duration::from_millis(300));
    assert!(
        !running_b(&s) && s.exists("state/drained"),
        "b should be left stopped with the state kept"
    );
    let r = host_run(&s, &["host", "wreck"]);
    assert!(
        all_running(&s) && no_state(&s) && r.out.contains("left stopped by an interrupted update"),
        "{}",
        r.out
    );
}

#[test]
fn a_leftover_of_an_older_version_is_taken_over() {
    // state in /run, no pid
    let s = host("legacy");
    s.set("legacy/drained", "runyard-runner@o.r.2.service\n");
    s.set(
        "legacy/maintenance",
        "updating since 2026-12-11 10:00:00Z\n",
    );
    s.set("active", "runyard-runner@o.r.1.service\n");
    let out = bootstrap(&s, "0").output();
    let (rc, text) = match out {
        Ok(o) => (
            o.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        ),
        Err(e) => panic!("{e}"),
    };
    assert_eq!(rc, 0, "{text}");
    assert!(
        text.contains("found 1 runner(s) left stopped by an interrupted update"),
        "{text}"
    );
    assert!(
        all_running(&s)
            && no_state(&s)
            && !s.exists("legacy/drained")
            && !s.exists("legacy/maintenance")
    );
    assert_eq!(s.get("result").split(' ').next(), Some("0"));
}

#[test]
fn runners_already_stopped_need_no_waiting() {
    let s = host("stopped");
    s.set("active", "");
    let mut c = start(&s, "0");
    for _ in 0..200 {
        if let Ok(Some(_)) = c.try_wait() {
            break;
        }
        sleep(Duration::from_millis(100));
    }
    let done = c.try_wait().ok().flatten();
    if done.is_none() {
        let _ = c.kill();
    }
    assert!(
        done.is_some_and(|st| st.success()) && all_running(&s),
        "{}",
        s.get("out")
    );
}

#[test]
fn a_running_update_is_not_a_leftover() {
    let s = host("running");
    s.set("busy", "user-o.r.1\n");
    let mut c = start(&s, "0");
    wait_for(&s, "the drain to wait for the job", drain_waits);
    let r = host_run(&s, &["host", "wreck"]);
    assert!(r.out.is_empty() && !running_b(&s), "{}", r.out);
    s.set("busy", "");
    let _ = code(&mut c);
    assert!(all_running(&s) && no_state(&s), "{}", s.get("out"));
}

#[test]
fn an_update_of_the_shell_version_still_drains() {
    // `bash bootstrap.sh` of 0.6 and older is recognised by bootstrap.sh in its command line;
    // its stand-in is testkit's under that name (not sleep: a multi-call coreutils, as on
    // Ubuntu 26.04, picks its tool by that name and would exit at once)
    let s = host("shell");
    s.mkdir("old");
    let old = s.p("old/bootstrap.sh");
    if let Err(e) = std::os::unix::fs::symlink(testkit::fake_program(), &old) {
        panic!("{e}");
    }
    let mut o = match std::process::Command::new(&old).arg("30").spawn() {
        Ok(c) => c,
        Err(e) => panic!("{e}"),
    };
    sleep(Duration::from_millis(200));
    assert!(
        matches!(o.try_wait(), Ok(None)),
        "the stand-in of the old update is not running"
    );
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", o.id())).unwrap_or_default();
    let started = stat
        .rsplit_once(") ")
        .and_then(|(_, rest)| rest.split(' ').nth(19))
        .unwrap_or_default()
        .to_string();
    s.set(
        "state/state",
        &format!(
            "updating since 2026-12-11 10:00:00Z\npid {} {started}\n",
            o.id()
        ),
    );
    s.set("state/drained", "runyard-runner@o.r.2.service\n");
    s.set("active", "runyard-runner@o.r.1.service\n");
    let r = host_run(&s, &["host", "wreck"]);
    let left_alone = r.out.is_empty() && !running_b(&s);
    let _ = o.kill();
    let _ = o.wait();
    assert!(left_alone, "the old update was not left alone: {}", r.out);
    let r = host_run(&s, &["host", "wreck"]);
    assert!(
        all_running(&s) && no_state(&s) && r.out.contains("left stopped by an interrupted update"),
        "{}",
        r.out
    );
}

#[test]
fn rollback_to_the_shell_release_drains_first() {
    let mut s = host("rollback");
    for (k, v) in [
        ("RUNYARD_OPT", "opt"),
        ("RUNYARD_SYSTEMD_DIR", "systemd"),
        ("RUNYARD_USR_BIN", "usr/runyard"),
    ] {
        let p = s.s(v);
        s.setenv(k, &p);
    }
    let old = "releases/20261211T000000Z-d1ce002";
    s.set(&format!("opt/{old}/hooks/job-started.sh"), "# shell hook\n");
    // a release of before 0.19: runyard-balance and runyard-recover, not runyard-master and
    // runyard-wreck
    s.set(
        &format!("opt/{old}/maintenance/runyard-recover.sh"),
        "# recover\n",
    );
    s.set(
        &format!("opt/{old}/maintenance/runyard-balance.sh"),
        "# balance\n",
    );
    s.mkdir(&format!("opt/{old}/systemd"));
    s.mkdir("systemd");
    s.mkdir("usr");
    for (link, to) in [
        ("opt/current", old),
        ("opt/hooks", "current/hooks"),
        ("opt/maintenance", "current/maintenance"),
    ] {
        if let Err(e) = std::os::unix::fs::symlink(to, s.p(link)) {
            panic!("{e}");
        }
    }
    let staged = host_run(&s, &["host", "release", "stage", "abcdef0"]);
    assert!(staged.ok(), "{}", staged.out);
    let new = staged
        .out
        .trim()
        .lines()
        .last()
        .unwrap_or_default()
        .to_string();
    let sw = host_run(&s, &["host", "release", "switch", &new]);
    assert!(sw.ok(), "{}", sw.out);
    s.set(
        "active",
        "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\nrunyard-master.service\n",
    );
    s.set("busy", "user-o.r.1\n");
    let mut c = s.spawn(BIN, &["host", "rollback", "--job-wait", "10"], &[], "out");
    wait_for(&s, "the rollback's drain to wait for the job", drain_waits);
    s.set("busy", "");
    let rc = code(&mut c);
    let out = s.get("out");
    let rest: String = s
        .get("active")
        .lines()
        .filter(|l| *l != "runyard-master.service")
        .map(|l| format!("{l}\n"))
        .collect();
    s.set("active", &rest);
    assert!(rc == 0 && out.contains("waiting for o/r #1"), "{out}");
    let current = std::fs::read_link(s.p("opt/current")).unwrap_or_default();
    assert_eq!(current.to_string_lossy(), old);
    assert!(all_running(&s) && no_state(&s));
    let logs: String = std::fs::read_dir(s.p("logs"))
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("rollback-"))
                .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    assert!(logs.contains("turned off runyard-master.service"), "{logs}");
}
