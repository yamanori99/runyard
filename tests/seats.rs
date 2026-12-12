//! Seats and turns (src/host/seats.rs, src/host/balance.rs): a runner is online only while it
//! holds one of `max-concurrent-jobs` seats; the others wait offline in `host seat-wait` (the
//! runner unit's ExecStartPre). Seats go first to repositories with fewer runners online, then
//! first come, first served; nothing is claimed during an update; a stopped waiter leaves the
//! queue. The balancer gives an idle runner's seat to a waiting one (safe stop, then queued
//! again) and never takes a busy runner's. The stand-in systemctl keeps unit states in
//! $FAKE/states (testkit).

use std::collections::BTreeMap;
use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;
use testkit::{Run, Sandbox};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

fn u(n: &str) -> String {
    format!("actions.runner.lab-{n}.service")
}

struct S {
    s: Sandbox,
    gates: BTreeMap<String, Child>,
}

impl S {
    fn new(name: &str) -> S {
        let mut s = Sandbox::new(
            &format!("seats-{name}"),
            &["systemctl", "journalctl", "pgrep"],
        );
        for (k, v) in [
            ("LAB_RUNNER_VAR", "var"),
            ("LAB_RUNNER_DRAIN_DIR", "var/maintenance"),
            ("LAB_RUNNER_DRAIN_LEGACY_DIR", "legacy"),
            ("LAB_RUNNER_LOCK", "bootstrap.pid"),
            ("LAB_RUNNER_BALANCE_LOCK", "balance.lock"),
            ("LAB_RUNNER_OS_DIR", "os"),
            ("LAB_RUNNER_CONF", "conf"),
            ("LAB_RUNNER_SEAT_DIR", "seats"),
        ] {
            let p = s.s(v);
            s.setenv(k, &p);
        }
        s.setenv("LAB_RUNNER_SEAT_POLL", "0.1");
        s.set("states", "");
        s.set("busy", "");
        s.set("log", "");
        s.set("conf", "LAB_RUNNER_MAX_CONCURRENT_JOBS=2\n");
        S {
            s,
            gates: BTreeMap::new(),
        }
    }
    fn conf(&self, text: &str) {
        self.s.set("conf", text);
    }
    fn state(&self, n: &str, st: &str) {
        let unit = u(n);
        let mut lines: Vec<String> = self
            .s
            .get("states")
            .lines()
            .filter(|l| l.split(' ').next() != Some(unit.as_str()))
            .map(String::from)
            .collect();
        lines.push(format!("{unit} {st}"));
        self.s.set("states", &(lines.join("\n") + "\n"));
    }
    fn seat(&self, n: &str, i: u32) {
        self.s
            .set(&format!("seats/seat.{}", u(n)), &format!("{i}\n"));
    }
    /// Start the ExecStartPre of runner `n` (its unit is activating).
    fn gate(&mut self, n: &str) {
        self.state(n, "activating");
        let out =
            fs::File::create(self.s.p(&format!("gate-{n}"))).unwrap_or_else(|e| panic!("{e}"));
        let err = out.try_clone().unwrap_or_else(|e| panic!("{e}"));
        let mut c = Command::new(BIN);
        c.args(["host", "seat-wait", &u(n)])
            .env("FAKE", self.s.t.path())
            .env("PATH", &self.s.path)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err);
        for (k, v) in &self.s.env {
            c.env(k, v);
        }
        let child = c.spawn().unwrap_or_else(|e| panic!("{e}"));
        self.gates.insert(n.into(), child);
        sleep(Duration::from_millis(300));
    }
    /// Is runner `n` still waiting for its seat?
    fn waiting(&mut self, n: &str) -> bool {
        self.gates
            .get_mut(n)
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }
    fn gate_out(&self, n: &str) -> String {
        self.s.get(&format!("gate-{n}"))
    }
    /// The runners holding seats, sorted, joined by spaces.
    fn seated(&self) -> String {
        let mut v: Vec<String> = fs::read_dir(self.s.p("seats"))
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        n.strip_prefix("seat.actions.runner.lab-")
                            .map(|x| x.trim_end_matches(".service").to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v.join(" ")
    }
    fn balance(&self, extra: &[(&str, &str)]) -> Run {
        self.s.run(BIN, &["host", "balance", "--once"], extra)
    }
    /// The verbs of start, stop and freeze in the log, in order.
    fn verbs(&self) -> String {
        self.s
            .get("log")
            .lines()
            .filter_map(|l| l.split(' ').next())
            .filter(|v| ["freeze", "stop", "start"].contains(v))
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn logged(&self, what: &str) -> bool {
        self.s.get("log").lines().any(|l| l == what)
    }
}

impl Drop for S {
    fn drop(&mut self) {
        for c in self.gates.values_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[test]
fn seats_go_to_the_first_runners_and_free_up_when_one_stops() {
    let mut s = S::new("basic");
    for n in ["a-1", "b-1", "c-1"] {
        s.gate(n);
    }
    assert!(!s.waiting("a-1") && !s.waiting("b-1") && s.waiting("c-1"));
    assert_eq!(s.seated(), "a-1 b-1");
    assert!(
        s.gate_out("c-1").contains(
            "waiting offline for a free job slot: 2 of 2 runners of this host are online"
        ),
        "the waiting one says why: {}",
        s.gate_out("c-1")
    );
    s.state("a-1", "active");
    s.state("b-1", "active");
    s.state("a-1", "inactive");
    sleep(Duration::from_millis(500));
    assert!(!s.waiting("c-1"));
    assert_eq!(s.seated(), "b-1 c-1");
    assert!(
        s.gate_out("c-1")
            .contains("a job slot is free: going online")
    );
}

#[test]
fn a_free_seat_goes_to_a_repository_with_no_runner_online() {
    let mut s = S::new("order");
    s.state("a-1", "active");
    s.state("b-1", "active");
    s.seat("a-1", 1);
    s.seat("b-1", 1);
    s.gate("a-2");
    s.gate("c-1");
    assert!(
        s.waiting("a-2") && s.waiting("c-1"),
        "with every seat taken both wait"
    );
    s.state("b-1", "inactive");
    sleep(Duration::from_millis(500));
    assert!(
        !s.waiting("c-1") && s.waiting("a-2"),
        "c (no runner online) before the earlier waiter of a"
    );
}

#[test]
fn no_seat_is_given_during_an_update() {
    let mut s = S::new("update");
    s.s.set("var/maintenance/state", "draining since now\n");
    s.gate("a-1");
    assert!(s.waiting("a-1") && s.seated().is_empty());
    let _ = fs::remove_dir_all(s.s.p("var/maintenance"));
    sleep(Duration::from_millis(500));
    assert!(!s.waiting("a-1"));
    assert_eq!(s.seated(), "a-1");
}

#[test]
fn without_a_limit_or_pausing_every_runner_goes_online() {
    let mut s = S::new("settings");
    s.conf("LAB_RUNNER_MAX_CONCURRENT_JOBS=1\nLAB_RUNNER_PAUSE_WHEN_FULL=off\n");
    s.gate("a-1");
    s.gate("b-1");
    assert!(
        !s.waiting("a-1") && !s.waiting("b-1"),
        "pause-when-full off"
    );
    let mut s = S::new("nolimit");
    s.conf("LAB_RUNNER_MAX_CONCURRENT_JOBS=0\n");
    for n in ["a-1", "b-1", "c-1"] {
        s.gate(n);
    }
    assert!(
        !s.waiting("a-1") && !s.waiting("b-1") && !s.waiting("c-1"),
        "no limit"
    );
}

#[test]
fn a_stopped_waiter_leaves_the_queue() {
    let mut s = S::new("stopped");
    s.conf("LAB_RUNNER_MAX_CONCURRENT_JOBS=1\n");
    s.gate("a-1");
    s.gate("b-1");
    let pid = s.gates.get("b-1").map(|c| c.id()).unwrap_or(0) as i32;
    // SAFETY: a signal to our own child; no memory effects.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let status = s.gates.get_mut("b-1").and_then(|c| c.wait().ok());
    assert!(
        status.is_some_and(|st| !st.success()),
        "SIGTERM ends the wait with an error code"
    );
    assert!(
        !s.s.exists(&format!("seats/wait.{}", u("b-1"))),
        "and leaves the queue"
    );
    let r = s.s.run(
        BIN,
        &["host", "seat-wait", "actions.runner.../x.service"],
        &[],
    );
    assert!(!r.ok(), "an invalid unit name is refused");
}

#[test]
fn a_lowered_limit_cuts_no_job() {
    let mut s = S::new("lowered");
    s.conf("LAB_RUNNER_MAX_CONCURRENT_JOBS=3\n");
    for (i, n) in ["a-1", "b-1", "c-1"].iter().enumerate() {
        s.state(n, "active");
        s.seat(n, i as u32 + 1);
    }
    s.s.set("busy", "gha-a-1\n");
    s.conf("LAB_RUNNER_MAX_CONCURRENT_JOBS=1\n");
    let r = s.balance(&[]);
    assert_eq!(
        s.verbs(),
        "freeze stop start",
        "the safe way: frozen, stopped, queued again"
    );
    assert!(
        r.out
            .contains("gave its seat up: 3 runners held seats, the limit is now 1"),
        "{}",
        r.out
    );
    s.balance(&[]);
    assert_eq!(
        s.seated(),
        "a-1",
        "the other idle runner follows; the busy one keeps its seat"
    );
    assert!(!s.s.get("log").contains(&u("a-1")));
    s.s.set("busy", "");
    s.balance(&[]);
    assert_eq!(s.seated(), "a-1", "at the limit nothing more is stopped");
    assert!(!s.s.get("log").contains(&u("a-1")));
    s.conf("LAB_RUNNER_MAX_CONCURRENT_JOBS=2\n");
    s.gate("b-1");
    assert!(
        !s.waiting("b-1"),
        "the limit raised again: a waiting runner comes online at once"
    );
    assert_eq!(s.seated(), "a-1 b-1");
}

#[test]
fn turns_give_an_idle_runners_seat_to_a_waiting_one() {
    let mut s = S::new("turns");
    s.state("a-1", "active");
    s.state("b-1", "active");
    s.seat("a-1", 1);
    s.seat("b-1", 1);
    s.s.set("busy", "gha-b-1\n");
    s.gate("c-1");
    // idle for less than the dwell (longer than any machine's uptime)
    s.balance(&[("LAB_RUNNER_SEAT_DWELL", "999999999")]);
    assert!(!s.s.get("log").lines().any(|l| l.starts_with("stop")) && s.waiting("c-1"));
    let r = s.balance(&[("LAB_RUNNER_SEAT_DWELL", "0")]);
    sleep(Duration::from_millis(500));
    assert_eq!(s.verbs(), "freeze stop start");
    assert!(
        r.out.contains(&format!("{} had no job for", u("a-1")))
            && r.out
                .contains(&format!("and gave its seat to {}", u("c-1"))),
        "{}",
        r.out
    );
    assert!(!s.waiting("c-1"), "the waiting runner got the seat");
    assert_eq!(s.seated(), "b-1 c-1", "the busy one kept its own");
    assert!(!s.logged(&format!("stop {}", u("b-1"))));
}

#[test]
fn a_seat_is_not_taken_from_the_waiters_own_repository() {
    let mut s = S::new("own");
    s.state("a-1", "active");
    s.state("b-1", "active");
    s.seat("a-1", 1);
    s.seat("b-1", 1);
    s.gate("a-2");
    s.balance(&[("LAB_RUNNER_SEAT_DWELL", "0")]);
    assert!(s.logged(&format!("stop {}", u("b-1"))) && !s.logged(&format!("stop {}", u("a-1"))));
}

#[test]
fn a_runner_handed_a_job_while_frozen_keeps_its_seat() {
    let mut s = S::new("race");
    s.state("a-1", "active");
    s.state("b-1", "active");
    s.seat("a-1", 1);
    s.seat("b-1", 1);
    s.s.set("busy", "gha-b-1\n");
    s.s.set("announce-on-freeze", &format!("{}\n", u("a-1")));
    s.gate("c-1");
    s.balance(&[("LAB_RUNNER_SEAT_DWELL", "0")]);
    assert!(s.logged(&format!("thaw {}", u("a-1"))));
    assert!(!s.logged(&format!("stop {}", u("a-1"))));
    assert!(s.waiting("c-1"));
}

#[test]
fn runners_paused_by_0_7_are_started_again() {
    let s = S::new("migration");
    s.state("a-1", "inactive");
    s.s.set("var/paused", &format!("{} 1700000000\n", u("a-1")));
    s.balance(&[]);
    assert!(s.logged(&format!("start {}", u("a-1"))) && !s.s.exists("var/paused"));
}
