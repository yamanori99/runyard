//! Seats and the allocator (src/host/seats.rs, src/host/balance.rs): a runner is online only
//! while it holds one of `max-concurrent-jobs` seats. `host seat-check` (the runner unit's
//! ExecCondition) takes a seat at once or leaves the runner on standby (exit 1: systemd skips the
//! start); nothing waits in it. The allocator starts a runner on standby when a seat is free for it
//! (a grant), moves an idle runner's seat to a repository that needs it (safe stop, then standby)
//! and never takes a busy runner's. Nothing is claimed during an update. The stand-in systemctl
//! keeps unit states in $FAKE/states (testkit).

use std::fs;
use testkit::{Run, Sandbox};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

fn u(n: &str) -> String {
    format!("actions.runner.lab-{n}.service")
}

struct S {
    s: Sandbox,
}

impl S {
    fn new(name: &str) -> S {
        let mut s = Sandbox::new(
            &format!("seats-{name}"),
            &["systemctl", "journalctl", "pgrep"],
        );
        for (k, v) in [
            ("RUNYARD_VAR", "var"),
            ("RUNYARD_DRAIN_DIR", "var/maintenance"),
            ("RUNYARD_DRAIN_LEGACY_DIR", "legacy"),
            ("RUNYARD_LOCK", "bootstrap.pid"),
            ("RUNYARD_BALANCE_LOCK", "balance.lock"),
            ("RUNYARD_OS_DIR", "os"),
            ("RUNYARD_CONF", "conf"),
            ("RUNYARD_SEAT_DIR", "seats"),
        ] {
            let p = s.s(v);
            s.setenv(k, &p);
        }
        s.set("states", "");
        s.set("busy", "");
        s.set("log", "");
        s.set("conf", "RUNYARD_MAX_CONCURRENT_JOBS=2\n");
        // what jobs may reach was checked (host/network.rs); see no_runner_goes_online_unchecked
        s.set("seats/network", "ok\n");
        S { s }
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
        // seen online just now, unless a test says otherwise (keepalive)
        if !self.s.exists(&format!("var/seen/{unit}")) {
            self.seen(n, 0);
        }
    }
    /// Runner `n` was last online `days` ago (host/keepalive.rs).
    fn seen(&self, n: &str, days: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.s.set(
            &format!("var/seen/{}", u(n)),
            &format!("{}\n", now - days * 86400),
        );
    }
    /// Start runner `n`: its unit's ExecCondition (`host seat-check`) decides; the unit is then
    /// active, or inactive on standby.
    fn gate(&self, n: &str) -> Run {
        self.state(n, "activating");
        let r = self.s.run(BIN, &["host", "seat-check", &u(n)], &[]);
        self.state(n, if r.ok() { "active" } else { "inactive" });
        r
    }
    fn standing_by(&self, n: &str) -> bool {
        self.s.exists(&format!("seats/wait.{}", u(n)))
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

#[test]
fn seats_go_to_the_first_runners_and_the_others_stand_by() {
    let s = S::new("basic");
    assert!(s.gate("a-1").ok() && s.gate("b-1").ok());
    let r = s.gate("c-1");
    assert_eq!(r.code, 1, "no seat: the start is skipped, not failed");
    assert!(
        r.out
            .contains("on standby, offline on purpose: all 2 job slots of this host are taken"),
        "the runner on standby says why: {}",
        r.out
    );
    assert!(s.standing_by("c-1"));
    assert_eq!(s.seated(), "a-1 b-1");
}

#[test]
fn the_allocator_starts_a_runner_on_standby_when_a_seat_is_free() {
    let s = S::new("free");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("c-1");
    s.state("a-1", "inactive");
    let r = s.balance(&[]);
    assert!(s.logged(&format!("start {}", u("c-1"))), "{}", r.out);
    assert!(r.out.contains("takes a free job slot"), "{}", r.out);
    assert!(s.gate("c-1").ok(), "the granted runner takes its seat");
    assert_eq!(s.seated(), "b-1 c-1");
    assert!(!s.standing_by("c-1"));
}

#[test]
fn a_free_seat_goes_to_a_repository_with_no_runner_online() {
    let s = S::new("order");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("a-2");
    s.gate("c-1");
    assert!(s.standing_by("a-2") && s.standing_by("c-1"));
    s.state("b-1", "inactive");
    s.balance(&[]);
    assert!(
        s.logged(&format!("start {}", u("c-1"))) && !s.logged(&format!("start {}", u("a-2"))),
        "c (no runner online) before the earlier one of a"
    );
}

#[test]
fn a_granted_seat_is_not_taken_by_a_runner_started_by_hand() {
    let s = S::new("grant");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("c-1");
    s.gate("d-1");
    s.state("a-1", "inactive");
    s.balance(&[]);
    let first = if s.logged(&format!("start {}", u("c-1"))) {
        "c-1"
    } else {
        "d-1"
    };
    let other = if first == "c-1" { "d-1" } else { "c-1" };
    assert!(!s.gate(other).ok(), "the seat is kept for {first}");
    assert!(s.gate(first).ok());
    assert_eq!(s.seated(), format!("b-1 {first}"));
}

#[test]
fn no_runner_goes_online_before_the_network_check_passed() {
    let s = S::new("network");
    let _ = fs::remove_file(s.s.p("seats/network"));
    let r = s.gate("a-1");
    assert!(!r.ok() && s.seated().is_empty() && s.standing_by("a-1"));
    assert!(
        r.out.contains("has not been checked since boot"),
        "{}",
        r.out
    );
    s.s.set("seats/network", "fail the access lists do not hold here\n");
    let r = s.gate("a-1");
    assert!(
        !r.ok() && r.out.contains("the access lists do not hold"),
        "{}",
        r.out
    );
    s.s.set("seats/network", "ok\n");
    assert!(s.gate("a-1").ok());
    assert_eq!(s.seated(), "a-1");
}

#[test]
fn no_runner_goes_online_without_the_disk_space_a_job_needs() {
    let s = S::new("disk");
    s.conf(&format!(
        "RUNYARD_MAX_CONCURRENT_JOBS=2\nRUNYARD_ROOT={}\nRUNYARD_MIN_FREE_GIB=999999999\n",
        s.s.p("").display()
    ));
    let r = s.gate("a-1");
    assert!(!r.ok() && s.seated().is_empty(), "{}", r.out);
    assert!(
        r.out.contains("less than min-free-gib (999999999 GiB)"),
        "{}",
        r.out
    );
    // the allocator does not start a runner for the free slot either, and says why once
    let r = s.balance(&[]);
    assert!(
        !s.logged(&format!("start {}", u("a-1"))),
        "{}",
        s.s.get("log")
    );
    assert!(
        r.out
            .contains("a job slot is free but no runner goes online: disk:"),
        "{}",
        r.out
    );
    s.conf(&format!(
        "RUNYARD_MAX_CONCURRENT_JOBS=2\nRUNYARD_ROOT={}\nRUNYARD_MIN_FREE_GIB=0\n",
        s.s.p("").display()
    ));
    assert!(s.gate("a-1").ok());
}

#[test]
fn no_seat_is_given_during_an_update() {
    let s = S::new("update");
    s.s.set("var/maintenance/state", "draining since now\n");
    let r = s.gate("a-1");
    assert!(!r.ok() && s.seated().is_empty());
    assert!(
        r.out.contains("an update or OS maintenance runs"),
        "{}",
        r.out
    );
    let _ = fs::remove_dir_all(s.s.p("var/maintenance"));
    assert!(s.gate("a-1").ok());
    assert_eq!(s.seated(), "a-1");
}

#[test]
fn without_a_limit_every_runner_goes_online() {
    // pause-when-full, retired in 0.19, no longer turns seats off: the limit holds
    let s = S::new("settings");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=1\nRUNYARD_PAUSE_WHEN_FULL=off\n");
    assert!(
        s.gate("a-1").ok() && !s.gate("b-1").ok(),
        "pause-when-full off is ignored"
    );
    let s = S::new("nolimit");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=0\n");
    for n in ["a-1", "b-1", "c-1"] {
        assert!(s.gate(n).ok(), "no limit: {n}");
    }
}

#[test]
fn only_runner_units_are_checked_and_the_old_name_still_works() {
    let s = S::new("names");
    let r = s.s.run(
        BIN,
        &["host", "seat-check", "actions.runner.../x.service"],
        &[],
    );
    assert_eq!(r.code, 2, "an invalid unit name is refused");
    s.state("a-1", "activating");
    let r = s.s.run(BIN, &["host", "seat-wait", &u("a-1")], &[]);
    assert!(
        r.ok(),
        "seat-wait (before 0.18) is the same check: {}",
        r.out
    );
}

#[test]
fn a_lowered_limit_cuts_no_job() {
    let s = S::new("lowered");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=3\n");
    for n in ["a-1", "b-1", "c-1"] {
        s.gate(n);
    }
    s.s.set("busy", "gha-a-1\n");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=1\n");
    let r = s.balance(&[]);
    assert_eq!(s.verbs(), "freeze stop", "the safe way: frozen, stopped");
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
    assert!(s.standing_by("b-1") && s.standing_by("c-1"));
    assert!(!s.s.get("log").contains(&u("a-1")));
    s.s.set("busy", "");
    s.balance(&[]);
    assert_eq!(s.seated(), "a-1", "at the limit nothing more is stopped");
    assert!(!s.s.get("log").contains(&u("a-1")));
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=2\n");
    s.balance(&[]);
    assert!(
        s.logged(&format!("start {}", u("b-1"))) || s.logged(&format!("start {}", u("c-1"))),
        "the limit raised again: a runner on standby is started"
    );
}

#[test]
fn turns_give_an_idle_runners_seat_to_a_busy_repository() {
    let s = S::new("turns");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("b-2");
    s.s.set("busy", "gha-b-1\n");
    // idle for less than the dwell (longer than any machine's uptime)
    s.balance(&[("RUNYARD_SEAT_DWELL", "999999999")]);
    assert!(!s.s.get("log").lines().any(|l| l.starts_with("stop")));
    let r = s.balance(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert_eq!(s.verbs(), "freeze stop start");
    assert!(
        r.out.contains(&format!("{} had no job for", u("a-1")))
            && r.out
                .contains(&format!("and gave its seat to {}", u("b-2"))),
        "{}",
        r.out
    );
    assert!(s.logged(&format!("start {}", u("b-2"))));
    assert!(
        s.gate("b-2").ok(),
        "the runner it was meant for takes the seat"
    );
    assert!(s.standing_by("a-1"));
    assert!(
        !s.logged(&format!("stop {}", u("b-1"))),
        "the busy one kept its own"
    );
}

#[test]
fn a_runner_on_standby_for_a_week_gets_a_seat_so_that_github_keeps_it() {
    let s = S::new("keepalive");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("a-2");
    s.seen("a-2", 6);
    // a-2 has an idle runner of its own online: turns would not move a seat to it
    s.balance(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(!s.s.get("log").lines().any(|l| l.starts_with("stop")));
    s.seen("a-2", 8);
    let r = s.balance(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(
        r.out.contains(&format!(
            "gave its seat to {}, which has not been online for 8 days (GitHub removes a runner after 14 days offline)",
            u("a-2")
        )),
        "{}",
        r.out
    );
    assert!(s.logged(&format!("start {}", u("a-2"))));
    assert!(s.gate("a-2").ok());
    // once online, it is seen again
    s.balance(&[("RUNYARD_SEAT_DWELL", "999999999")]);
    let t: u64 =
        s.s.get(&format!("var/seen/{}", u("a-2")))
            .trim()
            .parse()
            .unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    assert!(now - t < 60, "seen {t}, now {now}");
}

#[test]
fn no_seat_moves_to_a_repository_that_has_an_idle_runner_online() {
    let s = S::new("own");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("a-2");
    s.balance(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(!s.s.get("log").lines().any(|l| l.starts_with("stop")));
}

#[test]
fn a_runner_handed_a_job_while_frozen_keeps_its_seat() {
    let s = S::new("race");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("b-2");
    s.s.set("busy", "gha-b-1\n");
    s.s.set("announce-on-freeze", &format!("{}\n", u("a-1")));
    s.balance(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(s.logged(&format!("thaw {}", u("a-1"))));
    assert!(!s.logged(&format!("stop {}", u("a-1"))));
    assert!(!s.logged(&format!("start {}", u("b-2"))));
}

#[test]
fn runners_paused_by_0_7_are_started_again() {
    let s = S::new("migration");
    s.state("a-1", "inactive");
    s.s.set("var/paused", &format!("{} 1700000000\n", u("a-1")));
    s.balance(&[]);
    assert!(s.logged(&format!("start {}", u("a-1"))) && !s.s.exists("var/paused"));
}
