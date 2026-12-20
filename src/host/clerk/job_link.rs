//! Which GitHub job a runner runs: its run, its job id and name, and the address of its page, for
//! `status`, runyard-master's journal and the job-completed hook (0.20).
//!
//! The job id is not in a job's environment: the runner passes only the `github` context's
//! allowlisted keys (GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT, GITHUB_REPOSITORY, ...) to steps and
//! hooks, and the job's check run id stays in the `job` context. So:
//!
//! 1. The job-started hook notes the run (`actions-runner/_diag/.runyard-job`: repository, run
//!    id, attempt). The job can rewrite that file, so it is only a hint. runyard-observe (root)
//!    copies it, checked and rewritten, to `/run/runyard-seats/run.<unit>` while the unit is busy
//!    ([`note_run`]): runyard-scout cannot read the runners' homes (ProtectHome, and they are
//!    0750 to the runner's user).
//! 2. runyard-scout asks GitHub with the host's read token for the jobs of that run attempt and
//!    takes the one in progress on this runner (its GitHub name, which runyard derives from the
//!    host and the runner's number). Only the unit's own repository is asked.
//! 3. The result goes to `/run/runyard-scout/out/job.<unit>` (runyard-scout's). With the job confirmed it
//!    names the job's page; without (no token, GitHub unreachable, no such job on this runner) it
//!    names the run's page and says that the job could not be confirmed.

use crate::host::master::demand::{Api, ApiError};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// GitHub's web address (only github.com is served).
pub const WEB: &str = "https://github.com";

/// What the job-started hook notes, in the runner's directory.
pub const HINT: &str = ".runyard-job";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRef {
    /// owner/repo
    pub repo: String,
    pub run_id: u64,
    pub attempt: u32,
    /// The job's id (its check run), when GitHub confirmed it.
    pub job_id: Option<u64>,
    /// The job's name as GitHub shows it ("test (studies) - 1.13 - ubuntu-latest"), when known.
    pub name: Option<String>,
}

impl JobRef {
    pub fn run_url(&self) -> String {
        format!("{WEB}/{}/actions/runs/{}", self.repo, self.run_id)
    }

    /// The job's page, else the run's.
    pub fn url(&self) -> String {
        match self.job_id {
            Some(j) => format!("{}/job/{j}", self.run_url()),
            None => self.run_url(),
        }
    }

    /// "<url>", or "<run url> (the run; the job could not be confirmed)".
    pub fn link(&self) -> String {
        match self.job_id {
            Some(_) => self.url(),
            None => format!(
                "{} (the run; which of its jobs could not be confirmed)",
                self.url()
            ),
        }
    }
}

/// The hint's text for the job-started hook's environment, or None when any part is missing or
/// malformed.
pub fn hint_text(repo: &str, run_id: &str, attempt: &str) -> Option<String> {
    let (r, a) = (run_id.parse::<u64>().ok()?, attempt.parse::<u32>().ok()?);
    valid_repo(repo).then(|| format!("{repo}\n{r}\n{a}\n"))
}

/// The hint of a runner that serves `target`: (owner/repo, run id, attempt). A hint of a
/// repository the runner does not serve is ignored.
pub fn parse_hint(text: &str, target: &crate::target::Target) -> Option<(String, u64, u32)> {
    let mut l = text.lines().map(str::trim);
    let r = l.next()?;
    let run = l.next()?.parse().ok()?;
    let attempt = l.next()?.parse().ok()?;
    let (owner, name) = r.split_once('/')?;
    let ours = match target {
        crate::target::Target::Repo { owner: o, repo } => {
            owner.eq_ignore_ascii_case(o) && name.eq_ignore_ascii_case(repo)
        }
        crate::target::Target::Org { org } => owner.eq_ignore_ascii_case(org),
    };
    (ours && valid_repo(r) && run > 0 && attempt > 0).then(|| (r.to_string(), run, attempt))
}

fn valid_repo(r: &str) -> bool {
    r.split_once('/').is_some_and(|(o, n)| {
        let ok = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        ok(o) && ok(n) && !n.contains('/')
    })
}

/// The API path of a run attempt's jobs.
pub fn jobs_path(repo: &str, run: u64, attempt: u32) -> String {
    format!("/repos/{repo}/actions/runs/{run}/attempts/{attempt}/jobs?per_page=100")
}

/// From GitHub's answer for a run attempt's jobs: the job in progress on `runner` (id, name).
pub fn pick(reply: &serde_json::Value, runner: &str) -> Option<(u64, String)> {
    reply
        .get("jobs")?
        .as_array()?
        .iter()
        .filter(|j| j.get("runner_name").and_then(|v| v.as_str()) == Some(runner))
        .filter(|j| j.get("status").and_then(|v| v.as_str()) == Some("in_progress"))
        .find_map(|j| {
            let id = j.get("id")?.as_u64()?;
            let name = j.get("name")?.as_str()?.to_string();
            Some((id, name))
        })
}

/// Ask GitHub which job of the run is running on `runner`. Ok(None): GitHub answered, and no job of
/// that run attempt is in progress on this runner.
pub fn confirm(
    api: &dyn Api,
    repo: &str,
    run: u64,
    attempt: u32,
    runner: &str,
) -> Result<Option<(u64, String)>, ApiError> {
    let owner = repo.split_once('/').map_or(repo, |x| x.0);
    let v = api.get(owner, &jobs_path(repo, run, attempt))?;
    Ok(pick(&v, runner))
}

/// What `resolve` found.
#[derive(Debug, PartialEq)]
pub enum Found {
    /// No hint of the job-started hook yet (or none of a repository the runner serves).
    NoHint,
    /// The run is known, the job is not (yet): why.
    Run(JobRef, String),
    /// GitHub confirmed the job.
    Job(JobRef),
}

/// The key and runner name of `unit` (runyard-runner@<key>.service), if it is one of runyard's.
fn runner_of(unit: &str) -> Option<(&str, crate::runner_names::RunnerName)> {
    let key = unit
        .strip_prefix(crate::runner_names::UNIT_PREFIX)
        .and_then(|r| r.strip_suffix(".service"))
        .filter(|k| crate::target::valid_key(k))?;
    Some((key, crate::runner_names::RunnerName::from_key(key)?))
}

/// `<seat dir>/run.<unit>`: the run `unit`'s job belongs to, as runyard-observe copied it from
/// the job-started hook's hint (readable by runyard-scout).
pub fn run_file(unit: &str) -> PathBuf {
    crate::host::master::seats::dir().join(format!("run.{unit}"))
}

/// As root (runyard-observe), for a unit with a job: copy the hook's hint from the runner's home
/// to [`run_file`], checked against the repository the runner serves and written anew in the
/// form [`hint_text`] gives; without a valid hint the copy is removed.
pub fn note_run(unit: &str) {
    let hint = runner_of(unit).and_then(|(key, rn)| {
        let home = super::hooks::passwd_home(&crate::instance::user_of(key))?;
        let t = crate::instance::read_untrusted(&home.join("actions-runner/_diag").join(HINT), 512)
            .ok()?;
        let (repo, run, attempt) = parse_hint(&t, &rn.target)?;
        hint_text(&repo, &run.to_string(), &attempt.to_string())
    });
    let f = run_file(unit);
    match hint {
        Some(t) if fs::read_to_string(&f).ok().as_deref() != Some(t.as_str()) => {
            let _ = crate::host::write_atomic(&f, t.as_bytes(), 0o644);
        }
        Some(_) => {}
        None => {
            let _ = fs::remove_file(&f);
        }
    }
}

/// Which job `unit` runs: the hook's hint as runyard-observe copied it ([`note_run`]), checked
/// with GitHub (`api`). `name`: the job's name as the runner logged it, used until GitHub confirms
/// one.
pub fn resolve(unit: &str, api: &dyn Api, host: &str, name: Option<String>) -> Found {
    resolve_from(&run_file(unit), unit, api, host, name)
}

fn resolve_from(hint: &Path, unit: &str, api: &dyn Api, host: &str, name: Option<String>) -> Found {
    let Some((_, rn)) = runner_of(unit) else {
        return Found::NoHint;
    };
    let Some((repo, run_id, attempt)) = crate::instance::read_untrusted(hint, 512)
        .ok()
        .and_then(|t| parse_hint(&t, &rn.target))
    else {
        return Found::NoHint;
    };
    let mut j = JobRef {
        repo: repo.clone(),
        run_id,
        attempt,
        job_id: None,
        name,
    };
    // the runner's name on GitHub is runyard's, from this host's name and its number
    match confirm(api, &repo, run_id, attempt, &rn.github_name(host)) {
        Ok(Some((id, n))) => {
            j.job_id = Some(id);
            j.name = Some(n);
            Found::Job(j)
        }
        Ok(None) => Found::Run(
            j,
            "GitHub shows no job of that run in progress on this runner".into(),
        ),
        Err(e) => Found::Run(j, e.to_string()),
    }
}

/// `<runyard-scout's directory>/job.<unit>`.
pub fn file(unit: &str) -> PathBuf {
    crate::host::scout::dir().join(format!("job.{unit}"))
}

/// The job a runner unit runs, as runyard-master recorded it (`dir`: the seat directory).
pub fn load_in(dir: &Path, unit: &str) -> Option<JobRef> {
    let t = fs::read_to_string(dir.join(format!("job.{unit}"))).ok()?;
    serde_json::from_str(&t).ok()
}

pub fn load(unit: &str) -> Option<JobRef> {
    load_in(&crate::host::scout::dir(), unit)
}

pub fn save(unit: &str, j: &JobRef) {
    if let Ok(t) = serde_json::to_string(j) {
        let _ = crate::host::write_atomic(&file(unit), format!("{t}\n").as_bytes(), 0o644);
    }
}

/// Forget every record (runyard-master's start: a job may have ended while it was not running, and
/// the jobs still running are looked up again).
pub fn forget_all() {
    let Ok(rd) = fs::read_dir(crate::host::scout::dir()) else {
        return;
    };
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with("job.") {
            let _ = fs::remove_file(e.path());
        }
    }
}

pub fn forget(unit: &str) {
    let _ = fs::remove_file(file(unit));
}

/// " (<job>, <link>)" for a log line about `unit`'s job, or "" when nothing is known.
pub fn about(unit: &str) -> String {
    match load(unit) {
        Some(j) => match &j.name {
            Some(n) => format!(" (job \"{n}\", {})", j.link()),
            None => format!(" ({})", j.link()),
        },
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(job: Option<u64>) -> JobRef {
        JobRef {
            repo: "example/A.jl".into(),
            run_id: 123,
            attempt: 2,
            job_id: job,
            name: Some("test (studies) - 1.13 - ubuntu-latest".into()),
        }
    }

    #[test]
    fn the_address_of_a_confirmed_job_is_its_page() {
        assert_eq!(
            r(Some(456)).url(),
            "https://github.com/example/A.jl/actions/runs/123/job/456"
        );
        assert_eq!(
            r(Some(456)).link(),
            "https://github.com/example/A.jl/actions/runs/123/job/456"
        );
    }

    #[test]
    fn without_a_job_id_the_address_is_the_runs_and_says_so() {
        assert_eq!(
            r(None).url(),
            "https://github.com/example/A.jl/actions/runs/123"
        );
        assert_eq!(
            r(None).link(),
            "https://github.com/example/A.jl/actions/runs/123 (the run; which of its jobs could not be confirmed)"
        );
    }

    #[test]
    fn a_hint_is_taken_only_for_a_repository_the_runner_serves_and_well_formed() {
        use crate::target::Target;
        let repo = Target::Repo {
            owner: "example".into(),
            repo: "A.jl".into(),
        };
        let t = hint_text("example/A.jl", "123", "2").unwrap_or_default();
        let want = Some(("example/A.jl".to_string(), 123, 2));
        assert_eq!(parse_hint(&t, &repo), want);
        let other = Target::Repo {
            owner: "example".into(),
            repo: "other".into(),
        };
        assert_eq!(parse_hint(&t, &other), None);
        let org = Target::Org {
            org: "example".into(),
        };
        assert_eq!(
            parse_hint(&t, &org),
            want,
            "an organization runner: any of its repositories"
        );
        let elsewhere = Target::Org {
            org: "someone".into(),
        };
        assert_eq!(parse_hint(&t, &elsewhere), None);
        assert_eq!(parse_hint("example/A.jl\nx\n1\n", &repo), None);
        assert_eq!(hint_text("example/A.jl", "", "1"), None);
        assert_eq!(hint_text("not a repo", "1", "1"), None);
        assert_eq!(hint_text("a/b/c", "1", "1"), None);
    }

    #[test]
    fn the_job_in_progress_on_this_runner_is_picked() {
        let reply = serde_json::json!({"total_count": 3, "jobs": [
            {"id": 1, "name": "other", "runner_name": "host-2", "status": "in_progress"},
            {"id": 2, "name": "done here", "runner_name": "host-1", "status": "completed"},
            {"id": 3, "name": "test (studies)", "runner_name": "host-1", "status": "in_progress"},
        ]});
        assert_eq!(pick(&reply, "host-1"), Some((3, "test (studies)".into())));
        assert_eq!(pick(&reply, "host-9"), None);
        assert_eq!(pick(&serde_json::json!({}), "host-1"), None);
    }

    struct Fake(Result<serde_json::Value, ()>);
    impl Api for Fake {
        fn get(&self, owner: &str, path: &str) -> Result<serde_json::Value, ApiError> {
            assert_eq!(owner, "example");
            assert_eq!(path, jobs_path("example/A.jl", 123, 2));
            self.0
                .clone()
                .map_err(|()| ApiError::Unreachable("no network".into()))
        }
    }

    #[test]
    fn github_confirms_the_job_or_says_why_not() {
        let reply = serde_json::json!({"jobs": [
            {"id": 456, "name": "test", "runner_name": "host-1", "status": "in_progress"}
        ]});
        let ok = Fake(Ok(reply));
        assert_eq!(
            confirm(&ok, "example/A.jl", 123, 2, "host-1").ok(),
            Some(Some((456, "test".into())))
        );
        assert_eq!(
            confirm(&ok, "example/A.jl", 123, 2, "host-2").ok(),
            Some(None)
        );
        let down = Fake(Err(()));
        assert!(confirm(&down, "example/A.jl", 123, 2, "host-1").is_err());
    }

    /// The hint is read from the copy runyard-observe made (not the runner's home, which
    /// runyard-scout cannot read), and only for the repository the unit serves.
    #[test]
    fn the_job_is_resolved_from_the_copied_hint() {
        let d = std::env::temp_dir().join(format!("runyard-joblink-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        let f = d.join("run.u");
        let unit = "runyard-runner@example.A.jl.1.service";
        let reply = serde_json::json!({"jobs": [
            {"id": 456, "name": "test", "runner_name": "host-1", "status": "in_progress"}
        ]});
        assert_eq!(
            resolve_from(&f, unit, &Fake(Ok(reply.clone())), "host", None),
            Found::NoHint,
            "no copy yet"
        );
        fs::write(
            &f,
            hint_text("example/A.jl", "123", "2").unwrap_or_default(),
        )
        .expect("write hint");
        match resolve_from(&f, unit, &Fake(Ok(reply.clone())), "host", None) {
            Found::Job(j) => assert_eq!(j.job_id, Some(456)),
            other => panic!("expected the job, got {other:?}"),
        }
        let other = "runyard-runner@example.other.1.service";
        assert_eq!(
            resolve_from(&f, other, &Fake(Ok(reply)), "host", None),
            Found::NoHint,
            "a hint of another repository is ignored"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_path_names_the_run_attempt() {
        assert_eq!(
            jobs_path("example/A.jl", 123, 2),
            "/repos/example/A.jl/actions/runs/123/attempts/2/jobs?per_page=100"
        );
    }
}
