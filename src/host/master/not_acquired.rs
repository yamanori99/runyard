//! Jobs GitHub cancelled as "not acquired by Runner ... even after multiple attempts": runyard-scout
//! finds them, `status` and `doctor` name them for a day, so that someone re-runs them.
//!
//! A runner runs one job per start (`run --once`, listener.rs). A job request that reaches its
//! listener after it took its job is left alone (actions/runner, Runner.cs: skipMessageDeletion),
//! and GitHub, which takes the runner for one that may run more jobs, may keep offering that job
//! to it until it gives up and cancels the job. This was seen when many jobs were queued at once
//! (2026-12-17); runyard cannot see it happen, only the result.
//!
//! The read token has Actions: read only, so the annotation that says "not acquired" cannot be
//! read. What can: the job ended `cancelled` with no runner, its run ended `failure`, and no job of
//! the run attempt failed. A run cancelled by a newer run of its concurrency group, or by a person,
//! ends `cancelled`; a matrix cancelled by a failing job (fail-fast) has that failed job.
//!
//! The queued jobs runyard-scout saw are watched; one that leaves the queue is looked up once
//! (and again, every minute, while its run has not ended).

use super::demand::Api;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// How long `status` and `doctor` name such a job, and the file keeps it (seconds).
pub const SHOWN_SECS: i64 = 24 * 3600;

/// A job left the queue: look it up after this long (seconds), so that GitHub has written its end.
const SETTLE_SECS: i64 = 10;

/// While its run has not ended, ask again this often, at most [`TRIES`] times.
const RETRY_SECS: i64 = 60;
const TRIES: u32 = 60;

/// At most this many lookups per look at GitHub: the rest wait for the next one.
const PER_LOOK: usize = 6;

/// A job GitHub cancelled as not acquired.
#[derive(Debug, Clone, PartialEq)]
pub struct Lost {
    /// Unix time it was found.
    pub at: i64,
    /// owner/repo
    pub repo: String,
    /// The job's page on GitHub.
    pub url: String,
    pub name: String,
}

/// A queued job runyard-scout watches.
#[derive(Debug, Clone, PartialEq)]
struct Watched {
    repo: String,
    /// It left the queue: look it up at this Unix time.
    due: Option<i64>,
    tries: u32,
}

/// The queued jobs seen, and those to look up.
#[derive(Debug, Default)]
pub struct Watch {
    jobs: BTreeMap<String, Watched>,
}

impl Watch {
    /// The queue as GitHub showed it at `now` (owner/repo and job pages): a job no longer there is
    /// due to be looked up, unless the queue of its repository is `unknown` now.
    pub fn saw(&mut self, queued: &[(String, String)], unknown: &dyn Fn(&str) -> bool, now: i64) {
        for (repo, url) in queued {
            if parse_url(url).is_none() {
                continue;
            }
            let w = self.jobs.entry(url.clone()).or_insert_with(|| Watched {
                repo: repo.clone(),
                due: None,
                tries: 0,
            });
            w.due = None;
        }
        for (url, w) in self.jobs.iter_mut() {
            if w.due.is_none() && !unknown(&w.repo) && !queued.iter().any(|(_, u)| u == url) {
                w.due = Some(now + SETTLE_SECS);
            }
        }
    }

    /// Look up the jobs that are due (at most [`PER_LOOK`]); the ones GitHub cancelled as not
    /// acquired are returned.
    pub fn look(&mut self, api: &dyn Api, now: i64) -> Vec<Lost> {
        let due: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, w)| w.due.is_some_and(|d| d <= now))
            .map(|(u, _)| u.clone())
            .take(PER_LOOK)
            .collect();
        let mut lost = vec![];
        for url in due {
            let Some(w) = self.jobs.get(&url).cloned() else {
                continue;
            };
            match judge(api, &w.repo, &url) {
                Verdict::Lost(name) => {
                    lost.push(Lost {
                        at: now,
                        repo: w.repo.clone(),
                        url: url.clone(),
                        name,
                    });
                    self.jobs.remove(&url);
                }
                Verdict::Other => {
                    self.jobs.remove(&url);
                }
                Verdict::Later if w.tries + 1 < TRIES => {
                    if let Some(x) = self.jobs.get_mut(&url) {
                        x.tries += 1;
                        x.due = Some(now + RETRY_SECS);
                    }
                }
                Verdict::Later => {
                    self.jobs.remove(&url);
                }
            }
        }
        lost
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    /// Cancelled as not acquired: the job's name.
    Lost(String),
    /// Anything else: taken by a runner, cancelled with its run, failed, ...
    Other,
    /// Not known yet (its run goes on, or GitHub could not be asked).
    Later,
}

/// (run id, job id) of a job page https://github.com/<owner>/<repo>/actions/runs/<run>/job/<id>.
fn parse_url(url: &str) -> Option<(String, u64, u64)> {
    let rest = url.strip_prefix(&format!("{}/", crate::host::clerk::job_link::WEB))?;
    let mut p = rest.split('/');
    let (owner, repo) = (p.next()?, p.next()?);
    if p.next()? != "actions" || p.next()? != "runs" {
        return None;
    }
    let run = p.next()?.parse().ok()?;
    if p.next()? != "job" {
        return None;
    }
    let job = p.next()?.split(['?', '#']).next()?.parse().ok()?;
    Some((format!("{owner}/{repo}"), run, job))
}

fn judge(api: &dyn Api, repo: &str, url: &str) -> Verdict {
    let Some((r, run, job)) = parse_url(url) else {
        return Verdict::Other;
    };
    if !r.eq_ignore_ascii_case(repo) {
        return Verdict::Other;
    }
    let owner = repo.split_once('/').map_or(repo, |x| x.0);
    let s = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
    };
    let Ok(j) = api.get(owner, &format!("/repos/{repo}/actions/jobs/{job}")) else {
        return Verdict::Later;
    };
    match s(&j, "status").as_str() {
        "completed" => {}
        "queued" | "waiting" | "pending" => return Verdict::Later,
        _ => return Verdict::Other,
    }
    if s(&j, "conclusion") != "cancelled" || !s(&j, "runner_name").is_empty() {
        return Verdict::Other;
    }
    let Ok(rv) = api.get(owner, &format!("/repos/{repo}/actions/runs/{run}")) else {
        return Verdict::Later;
    };
    if s(&rv, "status") != "completed" {
        return Verdict::Later;
    }
    if s(&rv, "conclusion") != "failure" {
        return Verdict::Other;
    }
    let attempt = j.get("run_attempt").and_then(|x| x.as_u64()).unwrap_or(1);
    let Ok(jobs) = api.get(
        owner,
        &crate::host::clerk::job_link::jobs_path(repo, run, attempt as u32),
    ) else {
        return Verdict::Later;
    };
    let failed = jobs
        .get("jobs")
        .and_then(|x| x.as_array())
        .is_some_and(|a| {
            a.iter().any(|x| {
                matches!(
                    x.get("conclusion").and_then(|c| c.as_str()),
                    Some("failure" | "timed_out" | "startup_failure")
                )
            })
        });
    if failed {
        Verdict::Other
    } else {
        Verdict::Lost(s(&j, "name"))
    }
}

pub fn path() -> PathBuf {
    crate::host::scout::dir().join("not-acquired")
}

/// Add `new` to the file, dropping what is older than [`SHOWN_SECS`] at `now`.
pub fn add(file: &Path, new: &[Lost], now: i64) {
    let mut all = read(file, now);
    all.extend(new.iter().cloned());
    let text: String = all
        .iter()
        .map(|l| format!("{}\t{}\t{}\t{}\n", l.at, l.repo, l.url, l.name))
        .collect();
    if text.is_empty() {
        let _ = fs::remove_file(file);
    } else {
        let _ = crate::host::write_atomic(file, text.as_bytes(), 0o644);
    }
}

/// The jobs found in the last [`SHOWN_SECS`] before `now`.
pub fn read(file: &Path, now: i64) -> Vec<Lost> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.splitn(4, '\t');
            Some(Lost {
                at: f.next()?.parse().ok()?,
                repo: f.next()?.to_string(),
                url: f.next()?.to_string(),
                name: f.next().unwrap_or("").to_string(),
            })
        })
        .filter(|l| l.at <= now + 300 && now - l.at < SHOWN_SECS)
        .collect()
}

/// For `status` and `doctor`.
pub fn summary(list: &[Lost]) -> Option<String> {
    if list.is_empty() {
        return None;
    }
    let jobs: Vec<String> = list
        .iter()
        .map(|l| format!("{} ({}, {})", l.url, l.repo, l.name))
        .collect();
    Some(format!(
        "jobs GitHub cancelled in the last 24 hours as not acquired by a runner (re-run them on GitHub): {}",
        jobs.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::master::demand::ApiError;
    use serde_json::{Value, json};

    const URL: &str = "https://github.com/o/a/actions/runs/7/job/9";

    struct Fake(BTreeMap<String, Value>);
    impl Api for Fake {
        fn get(&self, owner: &str, path: &str) -> Result<Value, ApiError> {
            assert_eq!(owner, "o");
            self.0
                .get(path)
                .cloned()
                .ok_or_else(|| ApiError::Unreachable(format!("no {path}")))
        }
    }

    fn github(job: Value, run: Value, jobs: Value) -> Fake {
        Fake(BTreeMap::from([
            ("/repos/o/a/actions/jobs/9".to_string(), job),
            ("/repos/o/a/actions/runs/7".to_string(), run),
            (crate::host::clerk::job_link::jobs_path("o/a", 7, 1), jobs),
        ]))
    }

    fn cancelled() -> Value {
        json!({"status": "completed", "conclusion": "cancelled", "runner_name": "", "name": "Pkg.test", "run_attempt": 1})
    }

    #[test]
    fn a_job_cancelled_with_no_runner_in_a_failed_run_with_no_failed_job_was_not_acquired() {
        let done = |c: &str| json!({"status": "completed", "conclusion": c});
        let jobs = json!({"jobs": [{"conclusion": "cancelled"}]});
        let gh = github(cancelled(), done("failure"), jobs.clone());
        assert_eq!(judge(&gh, "o/a", URL), Verdict::Lost("Pkg.test".into()));
        // a newer run of its concurrency group (or a person) cancelled the run
        let gh = github(cancelled(), done("cancelled"), jobs);
        assert_eq!(judge(&gh, "o/a", URL), Verdict::Other);
        // fail-fast: another job of the run failed
        let failed = json!({"jobs": [{"conclusion": "failure"}, {"conclusion": "cancelled"}]});
        let gh = github(cancelled(), done("failure"), failed);
        assert_eq!(judge(&gh, "o/a", URL), Verdict::Other);
        // taken by a runner
        let ran = json!({"status": "completed", "conclusion": "cancelled", "runner_name": "h-1"});
        let gh = github(ran, done("failure"), json!({"jobs": []}));
        assert_eq!(judge(&gh, "o/a", URL), Verdict::Other);
        // the run goes on, or GitHub cannot be asked: later
        let gh = github(cancelled(), json!({"status": "in_progress"}), json!({}));
        assert_eq!(judge(&gh, "o/a", URL), Verdict::Later);
        assert_eq!(judge(&Fake(BTreeMap::new()), "o/a", URL), Verdict::Later);
    }

    #[test]
    fn a_job_is_looked_up_once_it_has_left_the_queue() {
        let mut w = Watch::default();
        let q = vec![("o/a".to_string(), URL.to_string())];
        let gh = github(
            cancelled(),
            json!({"status": "completed", "conclusion": "failure"}),
            json!({"jobs": []}),
        );
        let known = |_: &str| false;
        w.saw(&q, &known, 100);
        assert!(w.look(&gh, 200).is_empty(), "still queued: not looked up");
        // its repository's queue is unknown: that the job is not seen says nothing
        w.saw(&[], &|_| true, 200);
        assert!(w.look(&gh, 200 + SETTLE_SECS).is_empty(), "queue unknown");
        w.saw(&[], &known, 300);
        assert!(w.look(&gh, 305).is_empty(), "not before it settles");
        let lost = w.look(&gh, 300 + SETTLE_SECS);
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].url, URL);
        assert!(w.look(&gh, 1000).is_empty(), "named once");
    }

    #[test]
    fn found_jobs_are_kept_for_a_day() {
        let dir = std::env::temp_dir().join(format!("runyard-lost-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let f = dir.join("not-acquired");
        let l = Lost {
            at: 1000,
            repo: "o/a".into(),
            url: URL.into(),
            name: "Pkg.test - Julia 1.13".into(),
        };
        add(&f, std::slice::from_ref(&l), 1000);
        assert_eq!(read(&f, 2000), vec![l.clone()]);
        assert!(summary(&read(&f, 2000)).is_some_and(|s| s.contains(URL) && s.contains("re-run")));
        assert!(read(&f, 1000 + SHOWN_SECS).is_empty());
        add(&f, &[], 1000 + SHOWN_SECS);
        assert!(!f.exists());
        assert_eq!(parse_url("https://github.com/o/a/actions/runs/7"), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
