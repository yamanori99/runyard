//! Seats and runyard-master (src/host/master/seats.rs, src/host/master/mod.rs): a runner is online only
//! while it holds one of `max-concurrent-jobs` seats. `host seat-check` (the runner unit's
//! ExecCondition) takes a seat at once or leaves the runner on standby (exit 1: systemd skips the
//! start); nothing waits in it. runyard-master starts a runner on standby when a seat is free for it
//! (a grant), moves an idle runner's seat to a repository that needs it (safe stop, then standby)
//! and never takes a busy runner's. Nothing is claimed during an update. The stand-in systemctl
//! keeps unit states in $FAKE/states (testkit).

use std::fs;
use testkit::{Run, Sandbox};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

/// The unit of runner `n` ("a-1": the first runner of repository o/a).
fn u(n: &str) -> String {
    let (repo, k) = n.rsplit_once('-').unwrap_or((n, "1"));
    format!("runyard-runner@o.{repo}.{k}.service")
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
            ("RUNYARD_MASTER_LOCK", "balance.lock"),
            ("RUNYARD_OS_DIR", "os"),
            ("RUNYARD_CONF", "conf"),
            ("RUNYARD_SEAT_DIR", "seats"),
            ("RUNYARD_JOB_DIR", "job"),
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
        // this host's channel made sure an hour ago that it runs a current runyard; see
        // a_host_not_known_to_be_current_takes_no_job
        s.set(
            "var/follow/history",
            &format!("{} ok up to date\n", hour_ago()),
        );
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
        self.observe(&[]);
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
                        n.strip_prefix("seat.runyard-runner@o.").map(|x| {
                            let k = x.trim_end_matches(".service");
                            match k.rsplit_once('.') {
                                Some((repo, n)) => format!("{repo}-{n}"),
                                None => k.to_string(),
                            }
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v.join(" ")
    }
    /// One look of runyard-observe at the stand-ins, as on a host before runyard-master's.
    fn observe(&self, extra: &[(&str, &str)]) -> Run {
        let r = self.s.run(BIN, &["host", "observe", "--once"], extra);
        assert!(r.ok(), "{}", r.out);
        r
    }
    /// runyard-observe's look, then runyard-master's: what both said.
    fn master(&self, extra: &[(&str, &str)]) -> Run {
        let seen = self.observe(extra);
        let m = self.s.run(BIN, &["host", "master", "--once"], extra);
        Run {
            code: m.code,
            out: format!("{}{}", seen.out, m.out),
        }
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
            .contains("on standby, offline on purpose: all 2 seats of this host are held"),
        "the runner on standby says why: {}",
        r.out
    );
    assert!(s.standing_by("c-1"));
    assert_eq!(s.seated(), "a-1 b-1");
    // the job hooks of a runner with a seat are told so, where its unit can read it: the unit
    // does not see the seats themselves
    let told = |n: &str| s.s.exists(&format!("job/seat.{}", u(n)));
    assert!(told("a-1") && told("b-1") && !told("c-1"));
    // and no longer once the runner has stopped: the next look at the seats drops both
    s.state("a-1", "inactive");
    let _ = s.gate("c-1");
    assert!(!told("a-1") && told("b-1"), "{}", s.seated());
}

#[test]
fn runyard_master_starts_a_runner_on_standby_when_a_seat_is_free() {
    let s = S::new("free");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("c-1");
    s.state("a-1", "inactive");
    let r = s.master(&[]);
    assert!(s.logged(&format!("start {}", u("c-1"))), "{}", r.out);
    assert!(r.out.contains("takes a free seat"), "{}", r.out);
    assert!(s.gate("c-1").ok(), "the granted runner takes its seat");
    assert_eq!(s.seated(), "b-1 c-1");
    assert!(!s.standing_by("c-1"));
}

/// runyard-observe's look is an input like the demand (observe/look.rs): a seat is given only on
/// a fresh one. Missing, or older than 10 s, no runner goes online and none takes a seat, and the
/// journal says why; the runners online stay.
#[test]
fn no_seat_is_given_without_a_fresh_look_at_the_host() {
    let s = S::new("unseen");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("c-1");
    s.state("a-1", "inactive");
    // the look runyard-observe left is a minute old
    s.observe(&[]);
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        - 60;
    let mut old: serde_json::Value =
        serde_json::from_str(&s.s.get("seats/observation.json")).unwrap_or_else(|e| panic!("{e}"));
    old["at"] = at.into();
    s.s.set("seats/observation.json", &old.to_string());
    let r = s.s.run(BIN, &["host", "master", "--once"], &[]);
    assert!(!s.logged(&format!("start {}", u("c-1"))), "{}", r.out);
    assert!(
        r.out.contains("observation: the last look is 6"),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("is runyard-observe.service running?"),
        "{}",
        r.out
    );
    // none at all: the runner's own start is refused too
    fs::remove_file(s.s.p("seats/observation.json")).unwrap_or_else(|e| panic!("{e}"));
    s.state("c-1", "activating");
    let r = s.s.run(BIN, &["host", "seat-check", &u("c-1")], &[]);
    assert!(!r.ok(), "{}", r.out);
    assert!(
        r.out.contains("runyard-observe has written none"),
        "{}",
        r.out
    );
    assert_eq!(s.seated(), "b-1");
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
    s.master(&[]);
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
    s.master(&[]);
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
    // runyard-master does not start a runner for the free slot either, and says why once
    let r = s.master(&[]);
    assert!(
        !s.logged(&format!("start {}", u("a-1"))),
        "{}",
        s.s.get("log")
    );
    assert!(
        r.out
            .contains("a seat is free but no runner goes online: disk:"),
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
fn a_runner_that_ended_after_its_job_takes_no_next_one_during_an_update() {
    // A runner ends after each job (run --once) and systemd starts it again: during an update
    // that start is refused, with a limit and without one, so a drain never waits for a job
    // taken after it began (seen with 0.19.2: two runners took a next job while draining).
    for (name, conf) in [
        ("once-limit", "RUNYARD_MAX_CONCURRENT_JOBS=2\n"),
        ("once-nolimit", "RUNYARD_MAX_CONCURRENT_JOBS=0\n"),
    ] {
        let s = S::new(name);
        s.conf(conf);
        assert!(s.gate("a-1").ok(), "{name}: online before the update");
        s.s.set("var/maintenance/state", "draining since now\n");
        let r = s.gate("a-1");
        assert!(
            !r.ok(),
            "{name}: started again during the update: {}",
            r.out
        );
        assert!(
            r.out.contains("an update or OS maintenance runs"),
            "{name}: {}",
            r.out
        );
        assert!(s.standing_by("a-1"), "{name}: not on standby");
        // runyard-master leaves it on standby until the update is over, then starts it
        s.master(&[]);
        assert!(
            !s.logged(&format!("start {}", u("a-1"))),
            "{name}: started during the update"
        );
        let _ = fs::remove_dir_all(s.s.p("var/maintenance"));
        s.master(&[]);
        assert!(
            s.logged(&format!("start {}", u("a-1"))),
            "{name}: not started after the update: {}",
            s.s.get("log")
        );
    }
}

#[test]
fn only_runner_units_are_checked() {
    let s = S::new("names");
    let r = s.s.run(
        BIN,
        &["host", "seat-check", "runyard-runner@../x.1.service"],
        &[],
    );
    assert_eq!(r.code, 2, "an invalid unit name is refused");
}

#[test]
fn a_lowered_limit_cuts_no_job() {
    let s = S::new("lowered");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=3\n");
    for n in ["a-1", "b-1", "c-1"] {
        s.gate(n);
    }
    s.s.set("busy", "user-o.a.1\n");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=1\n");
    let r = s.master(&[]);
    assert_eq!(s.verbs(), "freeze stop", "the safe way: frozen, stopped");
    assert!(
        r.out
            .contains("gave its seat up: 3 runners held seats, the limit is now 1"),
        "{}",
        r.out
    );
    s.master(&[]);
    assert_eq!(
        s.seated(),
        "a-1",
        "the other idle runner follows; the busy one keeps its seat"
    );
    assert!(s.standing_by("b-1") && s.standing_by("c-1"));
    assert!(!s.s.get("log").contains(&u("a-1")));
    s.s.set("busy", "");
    s.master(&[]);
    assert_eq!(s.seated(), "a-1", "at the limit nothing more is stopped");
    assert!(!s.s.get("log").contains(&u("a-1")));
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=2\n");
    s.master(&[]);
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
    s.s.set("busy", "user-o.b.1\n");
    // idle for less than the dwell (longer than any machine's uptime)
    s.master(&[("RUNYARD_SEAT_DWELL", "999999999")]);
    assert!(!s.s.get("log").lines().any(|l| l.starts_with("stop")));
    let r = s.master(&[("RUNYARD_SEAT_DWELL", "0")]);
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
    s.master(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(!s.s.get("log").lines().any(|l| l.starts_with("stop")));
    s.seen("a-2", 8);
    let r = s.master(&[("RUNYARD_SEAT_DWELL", "0")]);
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
    s.master(&[("RUNYARD_SEAT_DWELL", "999999999")]);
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

/// Free seats held back (here by the disk; on a host, mostly by memory) do not stop the
/// keepalive: an idle runner's seat still goes to a runner on standby for a week.
#[test]
fn a_runner_on_standby_for_a_week_gets_a_seat_while_free_seats_are_held_back() {
    let s = S::new("keepalive-held");
    let conf = |min: &str| {
        format!(
            "RUNYARD_MAX_CONCURRENT_JOBS=3\nRUNYARD_ROOT={}\nRUNYARD_MIN_FREE_GIB={min}\n",
            s.s.p("").display()
        )
    };
    s.conf(&conf("0"));
    assert!(s.gate("a-1").ok());
    assert!(s.gate("b-1").ok());
    s.conf(&conf("999999999"));
    assert!(!s.gate("a-2").ok());
    s.seen("a-2", 8);
    let r = s.master(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(
        r.out
            .contains("a seat is free but no runner goes online: disk:"),
        "{}",
        r.out
    );
    assert!(
        r.out.contains(&format!(
            "gave its seat to {}, which has not been online for 8 days",
            u("a-2")
        )),
        "{}",
        r.out
    );
    assert!(s.logged(&format!("start {}", u("a-2"))));
}

#[test]
fn no_seat_moves_to_a_repository_that_has_an_idle_runner_online() {
    let s = S::new("own");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("a-2");
    s.master(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(!s.s.get("log").lines().any(|l| l.starts_with("stop")));
}

#[test]
fn a_runner_handed_a_job_while_frozen_keeps_its_seat() {
    let s = S::new("race");
    s.gate("a-1");
    s.gate("b-1");
    s.gate("b-2");
    s.s.set("busy", "user-o.b.1\n");
    s.s.set("announce-on-freeze", &format!("{}\n", u("a-1")));
    s.master(&[("RUNYARD_SEAT_DWELL", "0")]);
    assert!(s.logged(&format!("thaw {}", u("a-1"))));
    assert!(!s.logged(&format!("stop {}", u("a-1"))));
    assert!(!s.logged(&format!("start {}", u("b-2"))));
}

/// A job known to grow far beyond its share keeps its room (job_sizes.rs, M1): with four seats
/// of 4 GiB on 17.5 GiB and a job that used 9 GiB last time, an idle runner gives its seat up
/// (the one using least), never the runner with the job, and no runner goes online in its place.
#[test]
fn an_idle_runner_gives_its_seat_up_to_a_heavy_job() {
    let s = S::new("heavy");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=4\nRUNYARD_MEMORY_PER_JOB=4G\n");
    s.s.set(
        "meminfo",
        &format!("MemTotal: {} kB\nMemAvailable: {} kB\n", 20 << 20, 16 << 20),
    );
    let meminfo = s.s.s("meminfo");
    let cg = s.s.s("cg");
    let env = [
        ("RUNYARD_MEMINFO", meminfo.as_str()),
        ("RUNYARD_CGROUP_ROOT", cg.as_str()),
    ];
    for n in ["a-1", "b-1", "c-1", "d-1"] {
        s.observe(&env);
        let r = s.s.run(BIN, &["host", "seat-check", &u(n)], &env);
        assert!(r.ok(), "{n}: {}", r.out);
        s.state(n, "active");
    }
    let gib = 1u64 << 30;
    for (n, used) in [
        ("a-1", gib),
        ("b-1", 300 << 20),
        ("c-1", 200 << 20),
        ("d-1", 100 << 20),
    ] {
        s.s.set(&format!("cgroup-{}", u(n)), &format!("/r/{n}"));
        for sub in ["listener", "job"] {
            s.s.set(&format!("cg/r/{n}/{sub}/cgroup.procs"), "");
        }
        s.s.set(&format!("cg/r/{n}/memory.current"), &used.to_string());
        s.s.set(&format!("cg/r/{n}/memory.high"), "max");
    }
    // a job runs on a-1: a Runner.Worker in its job cgroup, named in its journal
    let worker_bin = s.s.p("Runner.Worker");
    std::os::unix::fs::symlink("/bin/sleep", &worker_bin).unwrap_or_else(|e| panic!("{e}"));
    let mut worker = std::process::Command::new(&worker_bin)
        .arg("60")
        .spawn()
        .unwrap_or_else(|e| panic!("{e}"));
    s.s.set("cg/r/a-1/job/cgroup.procs", &format!("{}\n", worker.id()));
    s.s.set(
        &format!("journal-{}", u("a-1")),
        "2026-12-12 12:16:55Z: Running job: heavy - 1.13\n",
    );
    s.s.set(
        "var/weights.json",
        &format!(
            "{{\"{}\\theavy - 1.13\": {{\"peaks\": [{}], \"seen\": 1}}}}",
            "o.a",
            9 * gib
        ),
    );
    let r = s.master(&env);
    let _ = worker.kill();
    let _ = worker.wait();
    assert!(
        r.out
            .contains("heavy - 1.13 is counted as 10.3 GiB (its last 1 run(s))")
            && r.out
                .contains(&format!("{} gave its seat up while idle", u("d-1"))),
        "{}",
        r.out
    );
    assert!(
        s.logged(&format!("stop {}", u("d-1"))),
        "{}",
        s.s.get("log")
    );
    assert!(!s.logged(&format!("stop {}", u("a-1"))));
    assert_eq!(s.seated(), "a-1 b-1 c-1");
    assert_eq!(
        s.s.get(&format!("seats/expect.{}", u("a-1"))).trim(),
        // one run so far: its most and 15 % (job_sizes.rs, estimate)
        (9 * gib + 9 * gib * 15 / 100).to_string()
    );
}

/// While an update drains the runners, the jobs it waits for still run: runyard-master keeps
/// sharing their memory (learns them, M2-M4) and only leaves seats alone. Before 0.19.3 it did
/// nothing then, and a job slowed beside others stayed slowed after they ended.
#[test]
fn memory_is_still_shared_while_an_update_drains_the_runners() {
    let s = S::new("drain-memory");
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=4\nRUNYARD_MEMORY_PER_JOB=4G\n");
    s.s.set(
        "meminfo",
        &format!("MemTotal: {} kB\nMemAvailable: {} kB\n", 20 << 20, 16 << 20),
    );
    let meminfo = s.s.s("meminfo");
    let cg = s.s.s("cg");
    let env = [
        ("RUNYARD_MEMINFO", meminfo.as_str()),
        ("RUNYARD_CGROUP_ROOT", cg.as_str()),
    ];
    for n in ["a-1", "b-1"] {
        s.observe(&env);
        let r = s.s.run(BIN, &["host", "seat-check", &u(n)], &env);
        assert!(r.ok(), "{n}: {}", r.out);
        s.state(n, "active");
        s.s.set(&format!("cgroup-{}", u(n)), &format!("/r/{n}"));
        for sub in ["listener", "job"] {
            s.s.set(&format!("cg/r/{n}/{sub}/cgroup.procs"), "");
        }
        s.s.set(
            &format!("cg/r/{n}/memory.current"),
            &(100u64 << 20).to_string(),
        );
        s.s.set(&format!("cg/r/{n}/memory.high"), "max");
    }
    let gib = 1u64 << 30;
    let worker_bin = s.s.p("Runner.Worker");
    std::os::unix::fs::symlink("/bin/sleep", &worker_bin).unwrap_or_else(|e| panic!("{e}"));
    let mut worker = std::process::Command::new(&worker_bin)
        .arg("60")
        .spawn()
        .unwrap_or_else(|e| panic!("{e}"));
    s.s.set("cg/r/a-1/job/cgroup.procs", &format!("{}\n", worker.id()));
    s.s.set(
        &format!("journal-{}", u("a-1")),
        "2026-12-12 12:16:55Z: Running job: heavy - 1.13\n",
    );
    s.s.set(
        "var/weights.json",
        &format!(
            "{{\"{}\\theavy - 1.13\": {{\"peaks\": [{}], \"seen\": 1}}}}",
            "o.a",
            15 * gib
        ),
    );
    s.s.set("var/maintenance/state", "draining since now\n");
    let r = s.master(&env);
    let _ = worker.kill();
    let _ = worker.wait();
    assert!(
        r.out
            .contains("heavy - 1.13 is counted as 17.2 GiB (its last 1 run(s))"),
        "the running job is still watched: {}",
        r.out
    );
    assert!(
        !r.out.contains("gave its seat up") && !s.logged(&format!("stop {}", u("b-1"))),
        "seats are the drain's while it runs: {}",
        r.out
    );
}

/// What a finished job left in its runner's `job` cgroup is ended by runyard-master, once it has
/// seen that job end; what a runner holds in `job` without a job it saw is left alone.
#[test]
fn what_a_finished_job_left_behind_is_ended() {
    let s = S::new("leftover");
    let cg = s.s.s("cg");
    let env = [
        ("RUNYARD_CGROUP_ROOT", cg.as_str()),
        ("RUNYARD_LEFTOVER_GRACE", "0"),
        ("RUNYARD_MASTER_POLL", "0.2"),
        ("RUNYARD_OBSERVE_POLL", "0.2"),
    ];
    assert!(s.gate("a-1").ok());
    s.s.set(&format!("cgroup-{}", u("a-1")), "/r/a-1");
    s.s.set("cg/r/a-1/listener/cgroup.procs", "");
    let spawn = |bin: &std::path::Path| {
        std::process::Command::new(bin)
            .arg("60")
            .spawn()
            .unwrap_or_else(|e| panic!("{e}"))
    };
    let worker_bin = s.s.p("Runner.Worker");
    std::os::unix::fs::symlink("/bin/sleep", &worker_bin).unwrap_or_else(|e| panic!("{e}"));
    let mut worker = spawn(&worker_bin);
    let mut left = spawn(std::path::Path::new("sleep"));
    // before any job: a process in `job` is not a job's leftover
    s.s.set("cg/r/a-1/job/cgroup.procs", &format!("{}\n", left.id()));
    let first = s.master(&env);
    assert!(!first.out.contains("left behind"), "{}", first.out);
    assert!(left.try_wait().unwrap_or_else(|e| panic!("{e}")).is_none());
    // a job runs, then its Runner.Worker ends and `sleep` stays
    s.s.set(
        "cg/r/a-1/job/cgroup.procs",
        &format!("{}\n{}\n", worker.id(), left.id()),
    );
    let master =
        s.s.command(BIN, &["host", "master"], &env)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("{e}"));
    // runyard-observe beside it, as on a host: runyard-master sees the job end in its looks
    let mut observe =
        s.s.command(BIN, &["host", "observe"], &env)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("{e}"));
    std::thread::sleep(std::time::Duration::from_millis(1000));
    let _ = worker.kill();
    let _ = worker.wait();
    s.s.set("cg/r/a-1/job/cgroup.procs", &format!("{}\n", left.id()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut ended = None;
    while ended.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        ended = left.try_wait().unwrap_or_else(|e| panic!("{e}"));
    }
    let _ = std::process::Command::new("kill")
        .arg(master.id().to_string())
        .status();
    let _ = observe.kill();
    let _ = observe.wait();
    let o = master.wait_with_output().unwrap_or_else(|e| panic!("{e}"));
    if ended.is_none() {
        let _ = left.kill();
        let _ = left.wait();
    }
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        out.contains(&format!(
            "{}: ended 1 process(es) its last job left behind: sleep",
            u("a-1")
        )),
        "{out}"
    );
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(ended.and_then(|e| e.signal()), Some(9), "{out}");
}

/// A runner whose .env holds more than registration wrote there gets no seat: the listener
/// passes it to every job (listener.rs, env_intact), so it is not started until registered again.
#[test]
fn a_runner_whose_env_was_changed_gets_no_seat() {
    let s = S::new("env");
    let root = s.s.s("srv");
    s.conf(&format!(
        "RUNYARD_MAX_CONCURRENT_JOBS=2\nRUNYARD_ROOT={root}\nRUNYARD_MIN_FREE_GIB=1\n"
    ));
    let good = "LANG=C.UTF-8\nACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh\nACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh\n";
    s.s.set("srv/o.a.1/actions-runner/.env", good);
    s.s.set(
        "srv/o.b.1/actions-runner/.env",
        &format!("{good}LD_PRELOAD=/tmp/x.so\n"),
    );
    let r = s.gate("a-1");
    assert!(r.ok(), "{}", r.out);
    let r = s.gate("b-1");
    assert!(!r.ok(), "{}", r.out);
    assert!(
        r.out
            .contains("its .env sets LD_PRELOAD, which runyard does not set there"),
        "{}",
        r.out
    );
    assert_eq!(s.seated(), "a-1");
}

fn hour_ago() -> String {
    let o = std::process::Command::new("date")
        .args(["-u", "-d", "1 hour ago", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn a_host_not_known_to_be_current_takes_no_job() {
    let s = S::new("stale");
    s.s.set("var/follow/history", "2026-01-01T00:00:00Z ok up to date\n");
    let r = s.gate("a-1");
    assert!(!r.ok(), "{}", r.out);
    assert!(r.out.contains("runyard sync"), "{}", r.out);
    assert_eq!(s.seated(), "");
    // channel off: the one who runs runyard sync keeps it current
    s.conf("RUNYARD_MAX_CONCURRENT_JOBS=2\nRUNYARD_CHANNEL=off\n");
    let r = s.gate("a-1");
    assert!(r.ok(), "{}", r.out);
}

#[test]
fn a_host_below_the_minor_before_the_latest_release_takes_no_job() {
    let s = S::new("floor");
    s.s.set("var/follow/latest-release", "v99.5.0\n");
    let r = s.gate("a-1");
    assert!(!r.ok(), "{}", r.out);
    assert!(r.out.contains("older than 99.4.0"), "{}", r.out);
    assert_eq!(s.seated(), "");
}

/// A host's settings reach the limits its runners and runyard.slice get (0.23): the reserve
/// decides the jobs' budget, and swap and tasks are what the host says.
#[test]
fn the_hosts_settings_decide_what_a_runner_and_the_slice_get() {
    let s = S::new("tuning");
    s.conf(
        "RUNYARD_MAX_CONCURRENT_JOBS=4\nRUNYARD_MEMORY_RESERVE=4G\nRUNYARD_SWAP_PER_JOB=1G\nRUNYARD_TASKS_PER_JOB=2048\n",
    );
    s.s.set(
        "meminfo",
        &format!("MemTotal: {} kB\nMemAvailable: {} kB\n", 20 << 20, 16 << 20),
    );
    let meminfo = s.s.s("meminfo");
    let cg = s.s.s("cg");
    let env = [
        ("RUNYARD_MEMINFO", meminfo.as_str()),
        ("RUNYARD_CGROUP_ROOT", cg.as_str()),
    ];
    s.observe(&env);
    let r = s.s.run(BIN, &["host", "seat-check", &u("a-1")], &env);
    assert!(r.ok(), "{}", r.out);
    let gib = 1u64 << 30;
    // 20 GiB less the 4 GiB reserve, over 4 seats
    for want in [
        format!("MemoryLow={}", 4 * gib),
        format!("MemoryMax={}", 16 * gib),
        format!("MemorySwapMax={gib}"),
        "TasksMax=2048".to_string(),
    ] {
        assert!(
            s.s.get("calls").contains(&want),
            "{want}: {}\n{}",
            s.s.get("calls"),
            r.out
        );
    }
    // runyard.slice: the budget and runyard's own room; swap for the four seats
    s.state("a-1", "active");
    let r = s.master(&env);
    for want in [
        format!("MemoryMax={}", 16 * gib + (512 << 20)),
        format!("MemorySwapMax={}", 4 * gib),
    ] {
        assert!(
            s.s.get("calls").contains(&want),
            "{want}: {}\n{}",
            s.s.get("calls"),
            r.out
        );
    }
}
