//! The job hooks (`runyard hook job-started|job-completed`, what the installed hook entry points
//! run) on a stand-in runner home in a temporary directory: exactly the intended things are
//! deleted, unexpected input stops without deleting anything, forks and public repositories are
//! refused, and a job runs only on a runner that holds a seat. Needs neither root nor GitHub.
//! Rounding of free disk space is a unit test of the binary: hooks::tests::rounding_down.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use testkit::{Run, TempDir};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");
const UNIT: &str = "runyard-runner@me.repo.1.service";

struct H {
    t: TempDir,
    root: PathBuf,
    home: PathBuf,
    work: PathBuf,
    /// The event of a push to a private repository (GITHUB_EVENT_PATH).
    event: String,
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
        // the runner key example.draft.1 has the user ry-draft-20fe0c-1
        let home = root.join("example.draft.1");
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
        // this runner holds a seat, as every runner online does (0.19: the seats keep the limit)
        touch(&t.path().join(format!("job/seat.{UNIT}")));
        let _ = std::os::unix::fs::symlink(
            t.path().join("outside"),
            work.join("repo/repo/link-to-outside"),
        );
        let event = t.path().join("push-private.json");
        let _ = fs::write(
            &event,
            r#"{"ref":"refs/heads/main","repository":{"full_name":"me/repo","private":true}}"#,
        );
        let event = event.to_string_lossy().into_owned();
        let h = H {
            root,
            home,
            work,
            event,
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
    fn hook_cmd(&self, hook: &str, env: &[(&str, &str)]) -> Command {
        let mut c = Command::new(BIN);
        c.args(["hook", hook])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("RUNYARD_TESTING", "1")
            .env("RUNYARD_TEST_USER", "ry-draft-20fe0c-1")
            .env("RUNYARD_CONF", self.p("conf"))
            .env(
                "RUNYARD_TEST_TMPDIRS",
                format!("{} {}", self.p("tmp").display(), self.p("shm").display()),
            )
            .env("RUNYARD_SEAT_DIR", self.p("seats"))
            .env("RUNYARD_JOB_DIR", self.p("job"))
            .env("RUNYARD_SCOUT_DIR", self.p("scout"))
            .env("RUNYARD_TEST_UNIT", UNIT)
            .stdin(Stdio::null());
        // a coverage run (cargo llvm-cov) counts the hook too
        if let Ok(f) = std::env::var("LLVM_PROFILE_FILE") {
            c.env("LLVM_PROFILE_FILE", f);
        }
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
        r#"{"pull_request":{"head":{"repo":{"full_name":"me/repo"}}},"repository":{"private":true}}"#,
    );
    let deleted = ev("deleted.json", r#"{"pull_request":{"head":{"repo":null}}}"#);
    let wr_fork = ev(
        "wr-fork.json",
        r#"{"workflow_run":{"event":"pull_request","head_repository":{"full_name":"someone/fork","fork":true}}}"#,
    );
    let wr_own = ev(
        "wr-own.json",
        r#"{"workflow_run":{"event":"push","head_repository":{"full_name":"me/repo","fork":false}},"repository":{"private":true}}"#,
    );
    let push = ev(
        "push.json",
        r#"{"ref":"refs/heads/main","repository":{"full_name":"me/repo","private":true,"visibility":"private"}}"#,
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
    assert!(
        !r.ok()
            && r.out
                .contains("does not say whether the repository is public"),
        "an event that does not say is refused: {}",
        r.out
    );
    let r = run("push", Some(&push));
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
    let r = run("push", Some(&push));
    assert!(!r.ok() && r.out.contains("below the minimum"), "{}", r.out);
}

fn push_env<'a>(h: &'a H, more: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut v = vec![
        ("GITHUB_EVENT_NAME", "push"),
        ("GITHUB_REPOSITORY", "me/repo"),
        ("GITHUB_EVENT_PATH", h.event.as_str()),
    ];
    v.extend_from_slice(more);
    v
}

#[test]
fn a_job_runs_only_on_a_runner_that_holds_a_seat() {
    let h = H::new("seats");
    h.conf("RUNYARD_MAX_CONCURRENT_JOBS=2\n");
    let r = h.hook("job-started", &push_env(&h, &[]));
    assert!(
        r.ok()
            && r.out
                .contains("this runner holds one of this host's 2 seats"),
        "{}",
        r.out
    );
    // no seat: the job is refused with the reason, before anything of it runs
    let _ = fs::remove_file(h.p(&format!("job/seat.{UNIT}")));
    let r = h.hook("job-started", &push_env(&h, &[]));
    assert!(
        !r.ok()
            && r.out.contains(&format!(
                "this runner ({UNIT}) holds none of this host's 2 seats"
            ))
            && r.out.contains("Re-run the job"),
        "{}",
        r.out
    );
    // no limit: no seat is needed
    h.conf("RUNYARD_MAX_CONCURRENT_JOBS=0\n");
    let r = h.hook("job-started", &push_env(&h, &[]));
    assert!(
        r.ok() && r.out.contains("no limit on concurrent jobs"),
        "{}",
        r.out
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
    let env = push_env(&h, &[("RUNYARD_CGROUP_DIR", &cgs)]);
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
    assert!(!h.home.join("actions-runner/_diag/.runyard-oom").exists());
}

/// runyard-master stopped the job's steps for lack of memory and kept Runner.Worker: the
/// job-completed hook puts the reason into the job's log, as an error annotation. A record of
/// another job (another worker) says nothing.
#[test]
fn job_completed_says_why_runyard_stopped_the_job() {
    let h = H::new("stopped");
    let unit = "runyard-runner@me.repo.1.service";
    // what runyard-master wrote for this runner's hooks (job_files.rs)
    let seats = h.p("job");
    let _ = fs::create_dir_all(&seats);
    let reason = "runyard stopped the steps of this job because the host ran short of memory: the job used 5.6 GiB";
    let worker = "4242";
    let _ = fs::write(
        seats.join(format!("stopped.{unit}")),
        format!("{worker}\n{reason}\n"),
    );
    let s = seats.to_string_lossy().into_owned();
    let ws = h.ws("repo/repo");
    let env = [
        ("GITHUB_WORKSPACE", ws.as_str()),
        ("RUNYARD_JOB_DIR", s.as_str()),
        ("RUNYARD_TEST_UNIT", unit),
        ("RUNYARD_TEST_WORKER_PID", worker),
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

/// The job's log says which runyard runs it (name, version, commit) and on which host.
#[test]
fn job_started_says_where_the_job_runs_and_which_runyard() {
    let h = H::new("version");
    let osr = h.t.path().join("os-release");
    std::fs::write(&osr, "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 26.04 LTS\"\n").unwrap();
    let r = h.hook(
        "job-started",
        &[
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_REPOSITORY", "me/repo"),
            ("RUNNER_NAME", "node-1"),
            ("RUNYARD_OS_RELEASE", osr.to_str().unwrap()),
        ],
    );
    let line = r
        .out
        .lines()
        .find(|l| l.starts_with("runyard[job-started]: self-hosted: runner node-1 on "))
        .unwrap_or_else(|| panic!("{}", r.out));
    assert!(
        line.contains("(Ubuntu 26.04 LTS), runyard ") && line.contains(env!("CARGO_PKG_VERSION")),
        "{line}"
    );
    assert!(
        r.out
            .contains("this is not a GitHub-hosted machine, whatever the job's name says"),
        "{}",
        r.out
    );
}

/// sync lists the repositories whose README lacks the keep-private badge; their jobs warn (and
/// run), the others say nothing about it.
#[test]
fn a_job_warns_when_its_readme_lacks_the_keep_private_badge() {
    let h = H::new("badge");
    std::fs::write(h.p("unbadged"), "me/repo\n").unwrap();
    let r = h.hook("job-started", &push_env(&h, &[]));
    let warns = |out: &str| {
        out.lines()
            .any(|l| l.starts_with("::warning title=runyard: keep this repository private::"))
    };
    assert!(r.ok() && warns(&r.out), "{}", r.out);
    std::fs::write(h.p("unbadged"), "other/repo\n").unwrap();
    let r = h.hook("job-started", &push_env(&h, &[]));
    assert!(r.ok() && !warns(&r.out), "{}", r.out);
}

#[test]
fn a_job_warns_of_jobs_of_its_repository_that_github_has_not_handed_over() {
    let h = H::new("stuck");
    // what runyard-master passed on to this runner of runyard-scout's list (job_files.rs)
    let stuck = format!("job/stuck.{UNIT}");
    std::fs::write(
        h.p(&stuck),
        "me/repo\thttps://github.com/me/repo/actions/runs/1/job/2\t12\n",
    )
    .unwrap();
    let r = h.hook("job-started", &push_env(&h, &[]));
    let warns = |out: &str| {
        out.lines().any(|l| {
            l.starts_with("::warning title=runyard: a job of this repository is stuck::")
                && l.contains("/job/2 has waited 12 min")
        })
    };
    assert!(r.ok() && warns(&r.out), "{}", r.out);
    std::fs::write(
        h.p(&stuck),
        "other/repo\thttps://github.com/other/repo/actions/runs/1/job/2\t12\n",
    )
    .unwrap();
    let r = h.hook("job-started", &push_env(&h, &[]));
    assert!(r.ok() && !warns(&r.out), "{}", r.out);
}
