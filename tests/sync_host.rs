//! `host sync-start` / `sync-run` / `sync-follow` / `sync-cancel` (the host side of
//! `sync --apply`) with stand-ins for systemd-run, systemctl and the steps' commands (testkit):
//! the job runs detached, a busy runner is removed once its job has ended, an expired token leads
//! to a removal here only, tokens never reach a command line, and a bad job changes nothing.
//! Token files live where the host accepts them: /dev/shm/runyard-token.*.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::thread::sleep;
use std::time::Duration;
use testkit::{Run, Sandbox, fake_bin};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

struct H {
    s: Sandbox,
    tokens: Vec<String>,
}

impl H {
    fn new(name: &str) -> H {
        let mut s = Sandbox::new(&format!("sync-host-{name}"), &["systemd-run", "systemctl"]);
        let tools = fake_bin(s.t.path(), &["sync-step", "bootstrap"]);
        for d in ["records", "var", "log", "run"] {
            s.mkdir(d);
        }
        s.set("unit-mode", "");
        for (k, v) in [
            ("RUNYARD_RECORDS", "records"),
            ("RUNYARD_VAR", "var"),
            ("RUNYARD_LOG_DIR", "log"),
            ("RUNYARD_SYNC_RUN", "run/sync"),
        ] {
            let p = s.s(v);
            s.setenv(k, &p);
        }
        s.setenv("RUNYARD_SYNC_POLL", "0.2");
        // the job and token files are this user's: as for a run under sudo by this user
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        s.setenv("SUDO_UID", &uid.to_string());
        s.setenv(
            "RUNYARD_SYNC_PROGRAM",
            &tools.join("sync-step").to_string_lossy(),
        );
        s.setenv(
            "RUNYARD_UPDATE_BOOTSTRAP",
            &tools.join("bootstrap").to_string_lossy(),
        );
        H { s, tokens: vec![] }
    }
    /// A private token file with `content`; its path.
    fn tok(&mut self, name: &str, content: &str) -> String {
        let f = format!(
            "/dev/shm/runyard-token.synctest{}{name}",
            std::process::id()
        );
        let _ = fs::write(&f, format!("{content}\n"));
        let _ = fs::set_permissions(&f, fs::Permissions::from_mode(0o600));
        self.tokens.push(f.clone());
        f
    }
    fn host(&self, args: &[&str], extra: &[(&str, &str)]) -> Run {
        self.s.run(BIN, args, extra)
    }
    fn wait_unit(&self) {
        for _ in 0..200 {
            let alive = fs::read_to_string(self.s.p("unitpid"))
                .ok()
                .and_then(|p| p.trim().parse::<i32>().ok())
                // SAFETY: signal 0 only checks that the process exists.
                .is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0);
            if !alive {
                return;
            }
            sleep(Duration::from_millis(100));
        }
    }
    fn result_rc(&self) -> String {
        self.s
            .get("var/sync/result")
            .split(' ')
            .next()
            .unwrap_or("")
            .to_string()
    }
    fn steps(&self) -> String {
        self.s.get("steps.log")
    }
}

impl Drop for H {
    fn drop(&mut self) {
        if let Some(pid) = fs::read_to_string(self.s.p("unitpid"))
            .ok()
            .and_then(|p| p.trim().parse::<i32>().ok())
        {
            // SAFETY: a signal to a process we started.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        for t in &self.tokens {
            let _ = fs::remove_file(t);
        }
    }
}

#[test]
fn a_full_job_runs_detached_and_in_order() {
    let mut h = H::new("full");
    h.s.set(
        "records/o.old.1.json",
        r#"{"url":"https://github.com/o/old"}"#,
    );
    h.s.set("records/r-9.json", r#"{"url":"https://github.com/o/r"}"#);
    h.s.set("busy-o.old.1", "2");
    h.s.set("var/deregister/o.gone.1.json", r#"{"instance":"o.gone.1"}"#);
    let a = h.tok("a", "REGTOKENAAAAAAAAAAAAAAAA");
    let b = h.tok("b", "RMTOKENBBBBBBBBBBBBBBBBBB");
    let c = h.tok("c", "RMTOKENCCCCCCCCCCCCCCCCCC");
    let job = h.tok(
        "job",
        &format!(
            r#"{{"steps":[{{"do":"forget","instance":"o.gone.1"}},{{"do":"config","key":"max-concurrent-jobs","value":"3"}},{{"do":"add","repo":"o/r","instance":"o.r","count":3,"labels":null,"token":"{a}","removal-token":"{b}"}},{{"do":"remove","instance":"o.old.1","token":"{c}"}},{{"do":"update"}}],"wait_timeout":60}}"#
        ),
    );
    let r = h.host(&["host", "sync-start", &job], &[]);
    assert!(r.ok(), "{}", r.out);
    h.wait_unit();
    for f in [&job, &a, &b, &c] {
        assert!(!std::path::Path::new(f).exists(), "{f} was not taken");
    }
    assert!(
        !h.s.get("unitargv").contains("TOKEN"),
        "no token on the unit's command line"
    );
    let steps = h.steps();
    let verbs: Vec<&str> = steps.lines().filter_map(|l| l.split(' ').next()).collect();
    assert_eq!(
        verbs,
        ["config", "add", "remove", "remove", "remove", "bootstrap"],
        "{steps}"
    );
    assert!(
        steps.lines().any(|l| l.starts_with("add o/r --instance o.r --count 3 --token-file ")
            && l.contains(" --from-sync")
            && l.contains("[--token-file=REGTOKENAAAAAAAAAAAAAAAA] [--removal-token-file=RMTOKENBBBBBBBBBBBBBBBBBB]")),
        "add got both tokens through files: {steps}"
    );
    assert_eq!(
        steps
            .lines()
            .filter(|l| l.starts_with("remove o.old.1 --purge --yes --idle-only --token-file"))
            .count(),
        3,
        "the busy runner was tried again until idle: {steps}"
    );
    assert!(!steps.contains("unregister-later"));
    assert!(
        h.s.get("log/sync.out")
            .contains("o.old.1 is running a job; it is removed when the job has ended")
    );
    assert!(
        !h.s.exists("var/deregister/o.gone.1.json"),
        "the forgotten record is gone"
    );
    assert_eq!(h.result_rc(), "0");
    assert!(!h.s.exists("run/sync"), "tokens not kept");
    let r = h.host(&["host", "sync-follow"], &[]);
    assert!(
        r.out.contains("o.old.1 is running a job") && r.out.contains(": last sync: done at"),
        "{}",
        r.out
    );
}

#[test]
fn old_runners_are_kept_when_their_replacements_could_not_be_added() {
    let mut h = H::new("keep");
    for (i, url) in [("o.olda.1", "o/r"), ("o.oldb.1", "o/gone")] {
        h.s.set(
            &format!("records/{i}.json"),
            &format!(r#"{{"url":"https://github.com/{url}"}}"#),
        );
    }
    h.s.set("fail-add", "o/r");
    let a = h.tok("ka", "REGTOKENAAAAAAAAAAAAAAAA");
    let b = h.tok("kb", "RMTOKENBBBBBBBBBBBBBBBBBB");
    let job = h.tok(
        "kjob",
        &format!(
            r#"{{"steps":[{{"do":"add","repo":"o/r","instance":"o.r","count":2,"labels":null,"token":"{a}","removal-token":"{b}"}},{{"do":"remove","instance":"o.olda.1","token":null,"after-add":"o/r"}},{{"do":"remove","instance":"o.oldb.1","token":null}}],"wait_timeout":60}}"#
        ),
    );
    h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    h.wait_unit();
    let steps = h.steps();
    assert!(
        !steps.lines().any(|l| l.starts_with("remove o.olda.1")),
        "the runner whose replacement failed was not touched: {steps}"
    );
    assert!(h.s.exists("records/o.olda.1.json"));
    assert!(
        steps.lines().any(|l| l.starts_with("remove o.oldb.1")),
        "an unrelated removal still runs: {steps}"
    );
    assert!(!h.s.exists("records/o.oldb.1.json"));
    assert_eq!(h.result_rc(), "1");
    let out = h.s.get("log/sync.out");
    assert!(
        out.contains("o/olda #1 is kept: the runners that replace it (o/r) could not be added"),
        "{out}"
    );
}

#[test]
fn an_expired_removal_token_is_not_used() {
    let mut h = H::new("expired");
    h.s.set(
        "records/o.old.2.json",
        r#"{"url":"https://github.com/o/old"}"#,
    );
    let c = h.tok("c2", "RMTOKENCCCCCCCCCCCCCCCCCC");
    let job = h.tok(
        "job2",
        &format!(
            r#"{{"steps":[{{"do":"remove","instance":"o.old.2","token":"{c}"}}],"wait_timeout":60}}"#
        ),
    );
    h.host(
        &["host", "sync-start", &job, "--no-follow"],
        &[("RUNYARD_SYNC_TOKEN_FRESH", "0")],
    );
    h.wait_unit();
    let steps = h.steps();
    assert!(
        steps
            .lines()
            .any(|l| l.starts_with("remove o.old.2 --purge --yes --idle-only --unregister-later"))
            && !steps.contains("--token-file"),
        "{steps}"
    );
}

#[test]
fn a_runner_busy_past_the_wait_is_kept_and_the_next_step_runs() {
    let mut h = H::new("busy");
    h.s.set(
        "records/o.old.3.json",
        r#"{"url":"https://github.com/o/old"}"#,
    );
    h.s.set("busy-o.old.3", "1000");
    let job = h.tok(
        "job3",
        r#"{"steps":[{"do":"remove","instance":"o.old.3","token":null},{"do":"config","key":"max-concurrent-jobs","value":"2"}],"wait_timeout":1}"#,
    );
    h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    h.wait_unit();
    assert_eq!(h.result_rc(), "1");
    assert!(h.s.exists("records/o.old.3.json"));
    assert!(h.steps().lines().any(|l| l.starts_with("config set")));
    assert!(
        h.s.get("log/sync.out")
            .contains("still running a job after")
    );
}

#[test]
fn cancel_while_waiting_and_one_sync_at_a_time() {
    let mut h = H::new("cancel");
    h.s.set(
        "records/o.old.3.json",
        r#"{"url":"https://github.com/o/old"}"#,
    );
    h.s.set("busy-o.old.3", "1000");
    let job = h.tok(
        "job4",
        r#"{"steps":[{"do":"remove","instance":"o.old.3","token":null},{"do":"config","key":"max-concurrent-jobs","value":"2"}],"wait_timeout":600}"#,
    );
    h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    sleep(Duration::from_secs(1));
    let st = h.s.get("var/sync/state");
    assert!(st.contains("waiting for o.old.3 to finish its job"), "{st}");
    let job5 = h.tok("job5", r#"{"steps":[{"do":"update"}],"wait_timeout":1}"#);
    let r = h.host(&["host", "sync-start", &job5, "--no-follow"], &[]);
    assert!(
        !r.ok() && !std::path::Path::new(&job5).exists() && r.out.contains("already running"),
        "{}",
        r.out
    );
    h.host(&["host", "sync-cancel"], &[]);
    assert_eq!(h.result_rc(), "130");
    assert!(!h.steps().lines().any(|l| l.starts_with("config")));
}

#[test]
fn a_bad_job_changes_nothing() {
    let mut h = H::new("bad");
    let a = h.tok("a6", "REGTOKENAAAAAAAAAAAAAAAA");
    let job = h.tok(
        "job6",
        &format!(r#"{{"steps":[{{"do":"remove","instance":"../../etc","token":"{a}"}}],"wait_timeout":1}}"#),
    );
    let r = h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    assert!(
        !r.ok()
            && !h.s.exists("unitargv")
            && !std::path::Path::new(&a).exists()
            && !h.s.exists("run/sync")
            && r.out.contains("refused, nothing was changed"),
        "an invalid instance name refuses the whole job: {}",
        r.out
    );
    let a = h.tok("a7", "REGTOKENAAAAAAAAAAAAAAAA");
    let _ = fs::set_permissions(&a, fs::Permissions::from_mode(0o644));
    let job = h.tok(
        "job7",
        &format!(
            r#"{{"steps":[{{"do":"remove","instance":"o.x.1","token":"{a}"}}],"wait_timeout":1}}"#
        ),
    );
    let r = h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    assert!(
        !r.ok() && !h.s.exists("unitargv") && r.out.contains("accessible to group or others"),
        "{}",
        r.out
    );
    let job = h.tok(
        "job8",
        r#"{"steps":[{"do":"remove","instance":"o.x.1","token":"/etc/passwd"}],"wait_timeout":1}"#,
    );
    let r = h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    assert!(
        !r.ok()
            && std::path::Path::new("/etc/passwd").exists()
            && r.out.contains("unexpected token file"),
        "{}",
        r.out
    );
    let job = h.tok(
        "job9",
        r#"{"steps":[{"do":"shell","cmd":"id"}],"wait_timeout":1}"#,
    );
    let r = h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    assert!(
        !r.ok() && !h.s.exists("unitargv"),
        "an unknown step is refused: {}",
        r.out
    );
}

#[test]
fn a_job_for_a_machine_that_lays_out_events_writes_events() {
    let mut h = H::new("events");
    h.s.set(
        "records/o.olda.1.json",
        r#"{"url":"https://github.com/o/old"}"#,
    );
    h.s.set("busy-o.olda.1", "1");
    h.s.set("fail-add", "o/bad");
    let a = h.tok("ea", "REGTOKENAAAAAAAAAAAAAAAA");
    let b = h.tok("eb", "RMTOKENBBBBBBBBBBBBBBBBBB");
    let job = h.tok(
        "ejob",
        &format!(
            r#"{{"steps":[{{"do":"config","key":"max-concurrent-jobs","value":"3"}},{{"do":"add","repo":"o/bad","instance":"o.bad","count":2,"labels":null,"token":"{a}","removal-token":"{b}"}},{{"do":"remove","instance":"o.olda.1","token":null}}],"wait_timeout":60,"events":true}}"#
        ),
    );
    h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    h.wait_unit();
    assert_eq!(h.result_rc(), "1");
    let out = h.s.get("log/sync.out");
    // every line is an event; a step's own lines are its output
    for l in out.lines() {
        assert!(
            serde_json::from_str::<serde_json::Value>(l).is_ok_and(|v| v["event"].is_string()),
            "not an event: {l:?} in\n{out}"
        );
    }
    assert!(
        out.contains(r#"{"event":"output","text":"step: add o/bad"}"#),
        "{out}"
    );
    // with --events the lines go as they are, for the machine that lays them out
    let r = h.host(&["host", "sync-follow", "--events"], &[]);
    assert!(r.out.starts_with(&out), "{}", r.out);
    // without, they are laid out here: what was done, what failed (with its program's lines),
    // and a runner that waits for its job, said while it waits
    // (the marks follow the locale: the same on every machine)
    let r = h.host(&["host", "sync-follow"], &[("LC_ALL", "C")]);
    for want in [
        "  ok config set max-concurrent-jobs 3\n",
        "  XX add o/bad",
        "      step: add o/bad\n",
        "  o.olda.1 is running a job; it is removed when the job has ended",
        "  ok remove ",
    ] {
        assert!(r.out.contains(want), "missing {want:?} in:\n{}", r.out);
    }
    assert!(
        !r.out.contains("step: config"),
        "a step that worked keeps its lines to itself:\n{}",
        r.out
    );
    assert!(!r.out.contains("{\"event\""), "{}", r.out);
    // under the step they belong to
    let fail = r.out.find("  XX add o/bad").unwrap_or(usize::MAX);
    assert!(
        r.out
            .find("      step: add o/bad")
            .is_some_and(|i| i > fail),
        "{}",
        r.out
    );
}

/// `sync-follow --events` on a terminal (`ssh -t` gives the host one): the lines still go as
/// they are. Wrapped for the terminal, a long event was cut in two, and the machine that lays the
/// events out showed both halves as raw JSON.
#[test]
fn events_followed_on_a_terminal_are_not_wrapped() {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut h = H::new("events-tty");
    h.s.set(
        "records/o.old.3.json",
        r#"{"url":"https://github.com/o/old"}"#,
    );
    // busy for the 3 s the job waits: the sync runs while it is followed
    h.s.set("busy-o.old.3", "1000");
    let job = h.tok(
        "job-tty",
        r#"{"steps":[{"do":"remove","instance":"o.old.3","token":null},{"do":"config","key":"max-concurrent-jobs","value":"2"}],"wait_timeout":3,"events":true}"#,
    );
    h.host(&["host", "sync-start", &job, "--no-follow"], &[]);
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two descriptors; the null pointers ask for no name and defaults.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            // null_mut, not null: macOS takes *mut here and Linux *const, which *mut turns into
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty");
    // SAFETY: both descriptors were just opened and are owned here only.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let mut c = h.s.command(
        BIN,
        &["host", "sync-follow", "--events"],
        &[("COLUMNS", "60")],
    );
    let out = slave.try_clone().unwrap_or_else(|e| panic!("{e}"));
    c.stdout(std::process::Stdio::from(out))
        .stderr(std::process::Stdio::from(slave));
    let mut child = c.spawn().unwrap_or_else(|e| panic!("{e}"));
    // the child holds the terminal's other end now
    drop(c);
    let mut seen = vec![];
    // ends with EIO once the child has closed the terminal
    let mut m = std::fs::File::from(master);
    let mut buf = [0u8; 4096];
    loop {
        match m.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
        }
    }
    let _ = child.wait();
    let seen = String::from_utf8_lossy(&seen);
    assert!(
        seen.lines().any(|l| l.trim_end().len() > 60),
        "no line is longer than the terminal, so nothing was tested:\n{seen}"
    );
    for l in seen.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        assert!(
            serde_json::from_str::<serde_json::Value>(l).is_ok_and(|v| v["event"].is_string()),
            "not an event: {l:?} in\n{seen}"
        );
    }
}

/// `sync-start --install`: the start returns at once (so that your machine asks the next host's
/// sudo password now), the job installs the build first, and the rest of the job is run by the
/// program installed then. A build that could not be installed stops the job.
#[test]
fn a_job_installs_runyard_first_and_the_installed_program_runs_the_rest() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let build = format!("dev@{commit}");
    for fails in [false, true] {
        let mut h = H::new(if fails { "install-fails" } else { "install" });
        if fails {
            h.s.set("fail-install", "");
        }
        let job = h.tok(
            "ijob",
            r#"{"steps":[{"do":"config","key":"max-concurrent-jobs","value":"2"}],"wait_timeout":60,"events":true}"#,
        );
        let r = h.host(
            &[
                "host",
                "sync-start",
                &job,
                "--no-follow",
                "--install",
                &build,
                "--from",
                "/var/tmp/runyard-incoming",
            ],
            &[],
        );
        assert!(r.ok(), "{}", r.out);
        h.wait_unit();
        let steps = h.steps();
        let lines: Vec<&str> = steps.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some(
                format!("host install {build} --from /var/tmp/runyard-incoming --detach --events")
                    .as_str()
            ),
            "{steps}"
        );
        let out = h.s.get("log/sync.out");
        if fails {
            assert_eq!(lines.len(), 1, "{steps}");
            assert_eq!(h.result_rc(), "1");
            assert!(out.contains("runyard was not installed"), "{out}");
            continue;
        }
        // the rest of the job, without the install, goes to the installed program
        let run = h.s.s("run/sync/job.json");
        assert_eq!(
            lines.get(1).copied(),
            Some(format!("host sync-run {run}").as_str()),
            "{steps}"
        );
        let rest = h.s.get("run/sync/job.json");
        assert!(
            rest.contains("max-concurrent-jobs") && !rest.contains("install"),
            "{rest}"
        );
        assert!(
            out.contains(r#""event":"ok","text":"install runyard dev@"#),
            "{out}"
        );
    }
    // a build that does not parse is refused before anything runs
    let mut h = H::new("install-bad");
    let job = h.tok("bjob", r#"{"steps":[],"wait_timeout":60,"events":true}"#);
    let r = h.host(
        &[
            "host",
            "sync-start",
            &job,
            "--no-follow",
            "--install",
            "latest",
            "--from",
            "/x",
        ],
        &[],
    );
    assert!(
        !r.ok() && r.out.contains("the job was refused"),
        "{}",
        r.out
    );
    assert!(h.steps().is_empty());
}
