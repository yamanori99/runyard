//! The job hooks (`runyard hook job-started|job-completed`, what the installed hook entry points
//! run) on a stand-in runner home in a temporary directory: exactly the intended things are
//! deleted, unexpected input stops without deleting anything, forks and public repositories are
//! refused, and job slots are held by a process that lives as long as the job's worker (real
//! flock locks; a `sleep` stands in for Runner.Worker). Needs neither root nor GitHub; the last
//! test acts as two users and needs root and setpriv (it says when it is skipped).
//! Rounding of free disk space is a unit test of the binary: hooks::tests::rounding_down.

use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;
use testkit::{Run, TempDir};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

struct H {
    t: TempDir,
    root: PathBuf,
    home: PathBuf,
    work: PathBuf,
    workers: Vec<Child>,
}

fn worker() -> Child {
    Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start sleep: {e}"))
}

fn touch(p: &Path) {
    if let Some(d) = p.parent() {
        let _ = fs::create_dir_all(d);
    }
    let _ = fs::write(p, "");
}

/// The names in a directory, sorted, joined by spaces.
fn ls(p: &Path) -> String {
    let mut v: Vec<String> = fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.join(" ")
}

impl H {
    fn new(name: &str) -> H {
        let t = TempDir::new(&format!("hooks-{name}"));
        let root = t.path().join("srv");
        let home = root.join("test");
        let work = home.join("work");
        for d in [
            "actions-runner",
            "work/repo/repo/src",
            "work/repo/other",
            "work/old-repo/old-repo",
            "work/_tool/julia",
            "work/_actions/x",
            "work/_temp/junk",
            "work/_temp/_runner_file_commands",
            "work/_PipelineMapping/me",
            ".julia/packages/P",
            ".julia/compiled/v1",
            ".julia/registries/General",
            ".julia/juliaup",
            ".julia/config",
            ".juliaup/bin",
            ".cache/pip",
            ".local/bin",
            ".cargo",
            ".rustup",
            ".npm",
            ".m2",
        ] {
            let _ = fs::create_dir_all(home.join(d));
        }
        for d in [
            "outside",
            "tmp/job-tmpdir",
            "shm",
            "slots/slots",
            "slots/jobs",
        ] {
            let _ = fs::create_dir_all(t.path().join(d));
        }
        for f in [
            "actions-runner/.env",
            "work/repo/repo/src/a.jl",
            "work/repo/repo/.hidden",
            ".gitconfig",
            ".julia/config/startup.jl",
            ".bashrc",
        ] {
            touch(&home.join(f));
        }
        for f in ["outside/keep", "tmp/job-file", "shm/seg"] {
            touch(&t.path().join(f));
        }
        for i in 1..=16 {
            touch(&t.path().join(format!("slots/slots/slot-{i}")));
        }
        let _ = std::os::unix::fs::symlink(
            t.path().join("outside"),
            work.join("repo/repo/link-to-outside"),
        );
        let h = H {
            root,
            home,
            work,
            workers: vec![worker()],
            t,
        };
        h.conf("");
        h
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.t.path().join(rel)
    }
    /// The settings: the root, no minimum of free space, and `more`.
    fn conf(&self, more: &str) {
        let _ = fs::write(
            self.p("conf"),
            format!(
                "RUNYARD_ROOT={}\nRUNYARD_MIN_FREE_GIB=0\n{more}",
                self.root.display()
            ),
        );
    }
    fn worker_pid(&self, i: usize) -> String {
        self.workers
            .get(i)
            .map(|w| w.id().to_string())
            .unwrap_or_default()
    }
    fn kill_worker(&mut self, i: usize) {
        if let Some(w) = self.workers.get_mut(i) {
            let _ = w.kill();
            let _ = w.wait();
        }
    }
    fn hook_cmd(&self, hook: &str, env: &[(&str, &str)]) -> Command {
        let mut c = Command::new(BIN);
        c.args(["hook", hook])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("RUNYARD_TESTING", "1")
            .env("RUNYARD_TEST_USER", "gha-test")
            .env("RUNYARD_CONF", self.p("conf"))
            .env(
                "RUNYARD_TEST_TMPDIRS",
                format!("{} {}", self.p("tmp").display(), self.p("shm").display()),
            )
            .env("RUNYARD_TEST_SLOTS", self.p("slots"))
            .env("RUNYARD_TEST_WORKER_PID", self.worker_pid(0))
            .stdin(Stdio::null());
        for (k, v) in env {
            c.env(k, v);
        }
        c
    }
    fn hook(&self, hook: &str, env: &[(&str, &str)]) -> Run {
        let o = self
            .hook_cmd(hook, env)
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        Run {
            code: o.status.code().unwrap_or(-1),
            out: format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        }
    }
    fn ws(&self, rel: &str) -> String {
        self.work.join(rel).to_string_lossy().into_owned()
    }
    /// Is job slot `i` free (no one holds its lock)?
    fn slot_free(&self, i: u32) -> bool {
        let Ok(f) = fs::File::open(self.p(&format!("slots/slots/slot-{i}"))) else {
            return false;
        };
        // SAFETY: flock on a file descriptor we own; the lock is dropped with the file.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }
}

impl Drop for H {
    fn drop(&mut self) {
        // the slot holders the hooks left behind
        if let Ok(rd) = fs::read_dir(self.p("slots/jobs")) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("held-")
                    && let Some(pid) = fs::read_to_string(e.path())
                        .ok()
                        .and_then(|t| t.split_whitespace().next().and_then(|p| p.parse().ok()))
                {
                    // SAFETY: sending a signal to a process id has no memory effects.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                }
            }
        }
        for w in &mut self.workers {
            let _ = w.kill();
            let _ = w.wait();
        }
    }
}

#[test]
fn job_completed_cleans_exactly_what_it_should() {
    let h = H::new("completed");
    let r = h.hook("job-completed", &[("GITHUB_WORKSPACE", &h.ws("repo/repo"))]);
    assert!(r.ok(), "{}", r.out);
    assert!(
        h.work.join("repo/repo").is_dir() && ls(&h.work.join("repo/repo")).is_empty(),
        "workspace kept but empty"
    );
    assert!(
        h.p("outside/keep").is_file(),
        "files outside, reached via a symlink, are kept"
    );
    assert_eq!(ls(&h.work.join("_temp")), "_runner_file_commands");
    assert_eq!(
        ls(&h.work),
        "_PipelineMapping _temp repo",
        "_tool, _actions and other repositories deleted"
    );
    assert_eq!(ls(&h.work.join("repo")), "repo");
    assert!(h.home.join("actions-runner/.env").is_file() && h.home.join(".bashrc").is_file());
    assert_eq!(
        ls(&h.home),
        ".bashrc actions-runner work",
        "everything else in home deleted"
    );
    assert!(
        ls(&h.p("tmp")).is_empty() && ls(&h.p("shm")).is_empty(),
        "own entries in temp dirs deleted"
    );
}

#[test]
fn job_completed_ignores_lab_variables_of_a_job() {
    let h = H::new("lab-vars");
    let r = h.hook(
        "job-completed",
        &[
            ("GITHUB_WORKSPACE", &h.ws("repo/repo")),
            ("RUNYARD_ROOT", "/tmp"),
        ],
    );
    assert!(r.ok() && !h.home.join(".gitconfig").exists(), "{}", r.out);
}

#[test]
fn job_completed_without_a_workspace() {
    let h = H::new("no-ws");
    let r = h.hook("job-completed", &[]);
    assert!(r.ok(), "{}", r.out);
    assert_eq!(ls(&h.work), "_PipelineMapping _temp");
    assert!(!h.home.join(".julia").exists());
}

#[test]
fn unexpected_input_stops_without_deleting_anything() {
    for bad in ["/outside", "_tool/julia", "repo", "_temp/junk"] {
        let h = H::new("bad-ws");
        let ws = if bad.starts_with('/') {
            h.p("outside").to_string_lossy().into_owned()
        } else {
            h.ws(bad)
        };
        let r = h.hook("job-completed", &[("GITHUB_WORKSPACE", &ws)]);
        assert!(
            !r.ok() && h.home.join(".gitconfig").exists() && h.p("outside/keep").is_file(),
            "GITHUB_WORKSPACE={bad} must be refused: {}",
            r.out
        );
    }
    let h = H::new("bad-home");
    let home = h.t.path().to_string_lossy().into_owned();
    let r = h.hook(
        "job-completed",
        &[("HOME", &home), ("GITHUB_WORKSPACE", &h.ws("repo/repo"))],
    );
    assert!(
        !r.ok() && h.work.join("repo/repo/src/a.jl").is_file(),
        "HOME is not RUNYARD_ROOT/<instance>"
    );
    let r = h.hook(
        "job-completed",
        &[
            ("RUNYARD_TEST_USER", "runner"),
            ("GITHUB_WORKSPACE", &h.ws("repo/repo")),
        ],
    );
    assert!(
        !r.ok() && h.work.join("repo/repo/src/a.jl").is_file(),
        "the user is not one of runyard's"
    );
}

#[test]
fn job_started_refuses_forks_and_public_repositories_and_a_full_disk() {
    let h = H::new("started");
    let ev = |name: &str, text: &str| {
        let p = h.p(name);
        let _ = fs::write(&p, text);
        p.to_string_lossy().into_owned()
    };
    let fork = ev(
        "fork.json",
        r#"{"pull_request":{"head":{"repo":{"full_name":"someone/fork"}}}}"#,
    );
    let same = ev(
        "same.json",
        r#"{"pull_request":{"head":{"repo":{"full_name":"me/repo"}}}}"#,
    );
    let deleted = ev("deleted.json", r#"{"pull_request":{"head":{"repo":null}}}"#);
    let wr_fork = ev(
        "wr-fork.json",
        r#"{"workflow_run":{"event":"pull_request","head_repository":{"full_name":"someone/fork","fork":true}}}"#,
    );
    let wr_own = ev(
        "wr-own.json",
        r#"{"workflow_run":{"event":"push","head_repository":{"full_name":"me/repo","fork":false}}}"#,
    );
    let push = ev(
        "push.json",
        r#"{"ref":"refs/heads/main","repository":{"full_name":"me/repo"}}"#,
    );
    let public = ev(
        "public.json",
        r#"{"ref":"refs/heads/main","repository":{"full_name":"me/repo","private":false,"visibility":"public"}}"#,
    );
    let run = |event: &str, path: Option<&str>| {
        let mut env = vec![
            ("GITHUB_EVENT_NAME", event),
            ("GITHUB_REPOSITORY", "me/repo"),
        ];
        if let Some(p) = path {
            env.push(("GITHUB_EVENT_PATH", p));
        }
        h.hook("job-started", &env)
    };
    let r = run("push", None);
    assert!(r.ok(), "push runs: {}", r.out);
    assert!(
        !h.home.join(".gitconfig").exists()
            && !h.home.join(".julia").exists()
            && ls(&h.p("tmp")).is_empty()
            && h.work.join("_actions/x").is_dir()
            && h.work.join("repo/repo/src/a.jl").is_file(),
        "start empties home and temp dirs and keeps the work area (_actions etc.)"
    );
    assert!(
        run("pull_request", Some(&same)).ok(),
        "a PR from the same repository runs"
    );
    let r = run("pull_request", Some(&fork));
    assert!(
        !r.ok() && r.out.contains("another repository (someone/fork"),
        "{}",
        r.out
    );
    assert!(
        !run("pull_request_target", Some(&fork)).ok(),
        "pull_request_target from a fork"
    );
    // workflow_run started by a fork's pull request: the event name says nothing about forks
    let r = run("workflow_run", Some(&wr_fork));
    assert!(!r.ok() && r.out.contains("someone/fork"), "{}", r.out);
    assert!(
        run("workflow_run", Some(&wr_own)).ok(),
        "workflow_run from this repository runs"
    );
    assert!(run("push", Some(&push)).ok(), "push with its event runs");
    let r = run("push", Some(&public));
    assert!(
        !r.ok() && r.out.contains("repository is public"),
        "{}",
        r.out
    );
    let r = run("pull_request", Some(&deleted));
    assert!(
        !r.ok() && r.out.contains("could not determine"),
        "{}",
        r.out
    );
    assert!(
        !run("pull_request", None).ok(),
        "a PR without its event is refused"
    );
    let _ = fs::write(
        h.p("conf"),
        format!(
            "RUNYARD_ROOT={}\nRUNYARD_MIN_FREE_GIB=99999999\n",
            h.root.display()
        ),
    );
    let r = run("push", None);
    assert!(!r.ok() && r.out.contains("below the minimum"), "{}", r.out);
}

fn push_env<'a>(more: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut v = vec![
        ("GITHUB_EVENT_NAME", "push"),
        ("GITHUB_REPOSITORY", "me/repo"),
    ];
    v.extend_from_slice(more);
    v
}

#[test]
fn job_slots_are_held_for_the_job_and_freed_after_it() {
    let mut h = H::new("slots");
    let other = h.root.join("other");
    let _ = fs::create_dir_all(other.join("work"));
    let other = other.to_string_lossy().into_owned();
    h.conf("RUNYARD_MAX_CONCURRENT_JOBS=1\nRUNYARD_SLOT_WAIT_SECONDS=2\n");
    let r = h.hook("job-started", &push_env(&[]));
    assert!(
        r.ok()
            && !h.slot_free(1)
            && r.out.contains("job slot 1 of 1")
            && h.p("slots/jobs/held-gha-test").is_file(),
        "the first job takes slot 1, held after the hook exits: {}",
        r.out
    );
    h.workers.push(worker());
    let w2 = h.worker_pid(1);
    let second = push_env(&[
        ("RUNYARD_TEST_USER", "gha-other"),
        ("HOME", &other),
        ("RUNYARD_TEST_WORKER_PID", &w2),
    ]);
    let r = h.hook("job-started", &second);
    assert!(
        !r.ok()
            && r.out
                .contains("all 1 job slots of this host are in use (gha-test )")
            && r.out
                .contains("STOP: no job slot of this host became free within 2 s")
            && r.out.contains("Re-run the job")
            && !h.p("slots/jobs/waiting-gha-other").exists()
            && !h.p("slots/jobs/held-gha-other").exists(),
        "a second job waits at most the limit, then is refused with the reason: {}",
        r.out
    );
    h.kill_worker(0);
    h.conf("RUNYARD_MAX_CONCURRENT_JOBS=1\nRUNYARD_SLOT_WAIT_SECONDS=20\n");
    let r = h.hook("job-started", &second);
    assert!(
        r.ok() && r.out.contains("got job slot 1 of 1 after waiting"),
        "when the first job's worker dies, the waiting job gets its slot: {}",
        r.out
    );
    let r = h.hook(
        "job-completed",
        &[
            ("RUNYARD_TEST_USER", "gha-other"),
            ("HOME", &other),
            ("RUNYARD_TEST_WORKER_PID", &w2),
        ],
    );
    sleep(Duration::from_millis(300));
    assert!(
        r.ok()
            && h.slot_free(1)
            && !h.p("slots/jobs/held-gha-other").exists()
            && r.out.contains("released job slot 1"),
        "job-completed frees the slot at once: {}",
        r.out
    );
    h.conf("RUNYARD_MAX_CONCURRENT_JOBS=0\n");
    let r = h.hook(
        "job-started",
        &push_env(&[("RUNYARD_TEST_WORKER_PID", &w2)]),
    );
    assert!(
        r.ok() && h.slot_free(1) && r.out.contains("no limit"),
        "0 means no limit: {}",
        r.out
    );
    h.conf("RUNYARD_MAX_CONCURRENT_JOBS=two\n");
    let r = h.hook(
        "job-started",
        &push_env(&[("RUNYARD_TEST_WORKER_PID", &w2)]),
    );
    assert!(
        r.ok() && r.out.contains("must be a number") && r.out.contains("job slot 1 of 2"),
        "an invalid limit is reported and the default 2 is used: {}",
        r.out
    );
    let _ = fs::remove_dir_all(h.p("slots/slots"));
    let r = h.hook(
        "job-started",
        &push_env(&[("RUNYARD_TEST_WORKER_PID", &w2)]),
    );
    assert!(
        r.ok() && r.out.contains("running without the limit"),
        "{}",
        r.out
    );
}

#[test]
fn job_slots_go_first_come_first_served() {
    let mut h = H::new("fifo");
    for d in ["b/work", "c/work"] {
        let _ = fs::create_dir_all(h.root.join(d));
    }
    h.conf("RUNYARD_MAX_CONCURRENT_JOBS=1\nRUNYARD_SLOT_WAIT_SECONDS=60\n");
    assert!(h.hook("job-started", &push_env(&[])).ok());
    h.workers.push(worker());
    h.workers.push(worker());
    let (wb, wc) = (h.worker_pid(1), h.worker_pid(2));
    let (hb, hc) = (
        h.root.join("b").to_string_lossy().into_owned(),
        h.root.join("c").to_string_lossy().into_owned(),
    );
    // B waits first but polls slowly; C comes later and polls fast. Without the queue, C would
    // win the slot.
    let b = h
        .hook_cmd(
            "job-started",
            &push_env(&[
                ("RUNYARD_TEST_USER", "gha-b"),
                ("HOME", &hb),
                ("RUNYARD_TEST_WORKER_PID", &wb),
                ("RUNYARD_TEST_SLOT_POLL", "2"),
            ]),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{e}"));
    sleep(Duration::from_millis(1500));
    let c = h
        .hook_cmd(
            "job-started",
            &push_env(&[
                ("RUNYARD_TEST_USER", "gha-c"),
                ("HOME", &hc),
                ("RUNYARD_TEST_WORKER_PID", &wc),
                ("RUNYARD_TEST_SLOT_POLL", "0.2"),
            ]),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{e}"));
    sleep(Duration::from_secs(1));
    h.kill_worker(0);
    let ob = b.wait_with_output().unwrap_or_else(|e| panic!("{e}"));
    let out_b =
        String::from_utf8_lossy(&ob.stdout).into_owned() + &String::from_utf8_lossy(&ob.stderr);
    assert!(
        out_b.contains("got job slot 1 of 1")
            && h.p("slots/jobs/held-gha-b").is_file()
            && h.p("slots/jobs/waiting-gha-c").is_file(),
        "the job that waited first gets the freed slot: {out_b}"
    );
    h.kill_worker(1);
    let oc = c.wait_with_output().unwrap_or_else(|e| panic!("{e}"));
    let out_c =
        String::from_utf8_lossy(&oc.stdout).into_owned() + &String::from_utf8_lossy(&oc.stderr);
    assert!(
        out_c.contains("got job slot 1 of 1")
            && h.p("slots/jobs/held-gha-c").is_file()
            && !h.p("slots/jobs/waiting-gha-c").exists(),
        "the later job gets it next: {out_c}"
    );
}

/// A record planted by another instance in the shared jobs directory does not fail this
/// instance's jobs. Needs root and setpriv to act as two users.
#[test]
fn records_planted_by_another_instance_are_ignored() {
    let have_setpriv = Command::new("sh")
        .args(["-c", "command -v setpriv"])
        .output()
        .is_ok_and(|o| o.status.success());
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 || !have_setpriv {
        eprintln!("skip - needs root and setpriv to act as two users");
        return;
    }
    let t = TempDir::new("hooks-planted");
    let d = t.path().display().to_string();
    let script = format!(
        "set -e; chmod 0755 {d}; mkdir -p {d}/slots {d}/jobs; : > {d}/slots/slot-1; : > {d}/slots/slot-2; chmod 1777 {d}/jobs; \
         setpriv --reuid=65532 --regid=65532 --clear-groups sh -c ': > {d}/jobs/held-gha-a; : > {d}/jobs/waiting-gha-a'; \
         printf 'RUNYARD_MAX_CONCURRENT_JOBS=2\\n' > {d}/conf; chmod 0644 {d}/conf; cp {BIN} {d}/runyard; chmod 0755 {d}/runyard; \
         sleep 60 & w=$!; rc=0; \
         setpriv --reuid=65533 --regid=65533 --clear-groups env -i PATH=/usr/bin:/bin RUNYARD_TESTING=1 RUNYARD_TEST_USER=gha-a \
           RUNYARD_CONF={d}/conf RUNYARD_TEST_SLOTS={d} RUNYARD_TEST_WORKER_PID=$w {d}/runyard hook slot-test > {d}/out 2>&1 || rc=$?; \
         pkill -u 65533 -f runyard-slot-holder || true; kill $w; exit $rc"
    );
    let o = Command::new("sh").args(["-c", &script]).output();
    let out = fs::read_to_string(t.path().join("out")).unwrap_or_default();
    assert!(
        o.is_ok_and(|o| o.status.success()),
        "the hook's slot functions end with 0: {out}"
    );
    assert!(
        out.contains("belongs to another user"),
        "it says why it ignores the records: {out}"
    );
}

#[test]
fn a_job_is_told_its_memory_limit_and_when_it_was_killed_for_it() {
    let h = H::new("oom");
    let cg = h.p("cgroup");
    let _ = fs::create_dir_all(&cg);
    let _ = fs::write(cg.join("memory.max"), "6442450944\n");
    let events = |n: u32| {
        let _ = fs::write(
            cg.join("memory.events"),
            format!("low 0\nhigh 3\nmax 9\noom 1\noom_kill {n}\noom_group_kill 0\n"),
        );
    };
    events(1);
    let cgs = cg.to_string_lossy().into_owned();
    let env = push_env(&[("RUNYARD_CGROUP_DIR", &cgs)]);
    let r = h.hook("job-started", &env);
    assert!(
        r.ok()
            && r.out
                .contains("this job may use up to 6.0 GiB of memory (enforced by the host"),
        "{}",
        r.out
    );
    // nothing was killed during the job: no word about memory
    let done = [
        ("GITHUB_WORKSPACE", h.ws("repo/repo")),
        ("RUNYARD_CGROUP_DIR", cgs.clone()),
    ];
    let done: Vec<(&str, &str)> = done.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let r = h.hook("job-completed", &done);
    assert!(r.ok() && !r.out.contains("OUT OF MEMORY"), "{}", r.out);
    // two processes killed during the next job: the hook says so, with the limit and the remedy
    let r = h.hook("job-started", &env);
    assert!(r.ok(), "{}", r.out);
    events(3);
    let r = h.hook("job-completed", &done);
    assert!(
        r.ok()
            && r.out.contains(
                "OUT OF MEMORY: the kernel killed 2 process(es) of this job because the job exceeded its memory limit of 6.0 GiB"
            )
            && r.out.contains("runyard config set memory-per-job"),
        "{}",
        r.out
    );
    assert!(!h.p("slots/jobs/oom.gha-test").exists());
}

/// runyard-master stopped the job's steps for lack of memory and kept Runner.Worker: the
/// job-completed hook puts the reason into the job's log, as an error annotation. A record of
/// another job (another worker) says nothing.
#[test]
fn job_completed_says_why_runyard_stopped_the_job() {
    let h = H::new("stopped");
    let unit = "runyard-runner@me.repo.1.service";
    let seats = h.p("seats");
    let _ = fs::create_dir_all(&seats);
    let reason = "runyard stopped the steps of this job because the host ran short of memory: the job used 5.6 GiB";
    let worker = h.worker_pid(0);
    let _ = fs::write(
        seats.join(format!("stopped.{unit}")),
        format!("{worker}\n{reason}\n"),
    );
    let s = seats.to_string_lossy().into_owned();
    let ws = h.ws("repo/repo");
    let env = [
        ("GITHUB_WORKSPACE", ws.as_str()),
        ("RUNYARD_SEAT_DIR", s.as_str()),
        ("RUNYARD_TEST_UNIT", unit),
    ];
    let r = h.hook("job-completed", &env);
    assert!(
        r.ok()
            && r.out
                .contains(&format!("::error title=runyard stopped this job::{reason}"))
            && r.out.contains("STOPPED: runyard stopped the steps"),
        "{}",
        r.out
    );
    let _ = fs::write(
        seats.join(format!("stopped.{unit}")),
        format!("1\n{reason}\n"),
    );
    let r = h.hook("job-completed", &env);
    assert!(r.ok() && !r.out.contains("STOPPED"), "{}", r.out);
}
