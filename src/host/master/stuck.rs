//! Queued jobs that GitHub has not handed to this host's idle runners: runyard-scout names them
//! here, `runyard status` and `doctor` show them, and a job of the same repository warns of them
//! in its log, so that someone re-runs them (runyard-master passes each runner the jobs of its own
//! repository, job_files.rs: a job does not see this file). GitHub sometimes gives a queued job to a runner and
//! keeps it there although no runner here ever receives it; after a while GitHub cancels it as
//! "not acquired by Runner ... even after multiple attempts". A re-run goes to a runner that is
//! online (Known issues in CHANGELOG.md).

use std::fs;
use std::path::{Path, PathBuf};

/// A queued job that has waited 10 minutes (runyard-scout) while a runner of its repository is
/// online and idle here.
#[derive(Debug, Clone, PartialEq)]
pub struct Stuck {
    /// owner/repo
    pub repo: String,
    /// The job's page on GitHub.
    pub url: String,
    /// Minutes it has waited.
    pub minutes: u64,
}

pub fn path() -> PathBuf {
    crate::host::scout::dir().join("stuck")
}

/// One line each: owner/repo, URL, minutes (tab-separated).
pub fn text(list: &[Stuck]) -> String {
    list.iter()
        .map(|s| format!("{}\t{}\t{}\n", s.repo, s.url, s.minutes))
        .collect()
}

/// runyard-scout's list, of every repository: for runyard-master, status and doctor. A job's hook
/// reads its runner's own part (job_files.rs).
pub fn write(file: &Path, list: &[Stuck]) {
    let text = text(list);
    if text.is_empty() {
        let _ = fs::remove_file(file);
    } else {
        let _ = crate::host::write_atomic(file, text.as_bytes(), 0o644);
    }
}

pub fn read(file: &Path) -> Vec<Stuck> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some(Stuck {
                repo: f.next()?.to_string(),
                url: f.next()?.to_string(),
                minutes: f.next()?.parse().ok()?,
            })
        })
        .collect()
}

const WHY: &str = "GitHub has not handed them to the idle runners here (it may have given them to a runner that is gone, and cancels them later as not acquired); re-run them";

/// For `status` and `doctor`.
pub fn summary(list: &[Stuck]) -> Option<String> {
    if list.is_empty() {
        return None;
    }
    let jobs: Vec<String> = list
        .iter()
        .map(|s| format!("{} ({}, {} min)", s.url, s.repo, s.minutes))
        .collect();
    Some(format!("queued jobs waiting: {}; {WHY}", jobs.join(", ")))
}

/// For a job's log: the jobs of its repository that wait so (`::warning`, one each).
pub fn warnings(list: &[Stuck], repo: &str) -> Vec<String> {
    list.iter()
        .filter(|s| s.repo.eq_ignore_ascii_case(repo))
        .map(|s| {
            format!(
                "::warning title=runyard: a job of this repository is stuck::{} has waited {} min although runners are idle here: GitHub may have given it to a runner that is gone. Re-run it.",
                s.url, s.minutes
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuck_jobs_are_kept_shown_and_warned_of_in_their_repository() {
        let dir = std::env::temp_dir().join(format!("runyard-stuck-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let f = dir.join("stuck");
        let list = vec![Stuck {
            repo: "o/a".into(),
            url: "https://github.com/o/a/actions/runs/1/job/2".into(),
            minutes: 12,
        }];
        write(&f, &list);
        assert_eq!(read(&f), list);
        assert!(summary(&list).is_some_and(|s| s.contains("o/a, 12 min") && s.contains("re-run")));
        assert_eq!(warnings(&list, "O/A").len(), 1);
        assert!(warnings(&list, "o/b").is_empty());
        write(&f, &[]);
        assert!(!f.exists());
        assert_eq!(summary(&read(&f)), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
