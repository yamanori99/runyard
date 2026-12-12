//! How heavy each job is: what it used at most the last times it ran, by repository and job name
//! (as GitHub names it, matrix values included). runyard-master learns it, so that a job known to
//! grow far beyond its share keeps its room (M1 in runyard_sched::memory): another runner does not
//! go online while there is no room for both, instead of the heavy job being slowed or stopped.
//!
//! - When runyard-master first sees a job on a runner (Runner.Worker), it reads the job's name
//!   from the runner's journal ("Running job: <name>"), and writes what the job is known to need
//!   to `<seat dir>/expect.<unit>`, which the seat check reads too.
//! - While the job runs, it keeps the most the unit used (memory.current, every look).
//! - When the job ends, that is recorded in /var/lib/runyard/weights.json: the last
//!   [`KEEP`] values of each job, of which the largest is what it is expected to need.
//!
//! Nothing a job does is trusted beyond a number of bytes: the name only finds the record.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The values kept per job; the largest of them is what it is expected to need.
pub const KEEP: usize = 5;
/// Jobs kept at most (the ones seen longest ago go first).
pub const JOBS: usize = 1000;

#[derive(serde::Serialize, serde::Deserialize, Default, Debug, Clone, PartialEq)]
pub struct Record {
    /// The most the job used, the last times it ran, oldest first (bytes).
    pub peaks: Vec<u64>,
    /// When it ran last (unix seconds).
    pub seen: u64,
}

pub type Book = BTreeMap<String, Record>;

pub fn file(var_lib: &Path) -> PathBuf {
    var_lib.join("weights.json")
}

pub fn load(var_lib: &Path) -> Book {
    fs::read_to_string(file(var_lib))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save(var_lib: &Path, b: &Book) {
    if let Ok(t) = serde_json::to_string(b) {
        let _ = super::write_atomic(&file(var_lib), t.as_bytes(), 0o644);
    }
}

/// The record's key: the repository of a runner unit and the job's name.
pub fn key(unit: &str, job: &str) -> String {
    let repo = match unit
        .strip_prefix("runyard-runner@")
        .map(|i| i.trim_end_matches(".service"))
    {
        // owner.repo.n: the runners of a repository share their jobs' records
        Some(inst) => inst.rsplit_once('.').map_or(inst, |(r, _)| r),
        None => unit,
    };
    format!("{repo}\t{job}")
}

/// What a job is expected to need: the most of its last runs (0: never seen).
pub fn expected(b: &Book, key: &str) -> u64 {
    b.get(key)
        .and_then(|r| r.peaks.iter().max().copied())
        .unwrap_or(0)
}

/// Add a run of the job.
pub fn record(b: &mut Book, key: &str, peak: u64, now: u64) {
    let r = b.entry(key.to_string()).or_default();
    r.peaks.push(peak);
    if r.peaks.len() > KEEP {
        let extra = r.peaks.len() - KEEP;
        r.peaks.drain(..extra);
    }
    r.seen = now;
    while b.len() > JOBS {
        let Some(old) = b
            .iter()
            .min_by_key(|(k, r)| (r.seen, (*k).clone()))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        b.remove(&old);
    }
}

/// The name of the job a runner runs now, from the last "Running job: <name>" of its journal.
pub fn job_name(journal: &str) -> Option<String> {
    journal
        .lines()
        .rev()
        .find_map(|l| {
            l.split_once("Running job: ")
                .map(|x| x.1.trim().to_string())
        })
        .filter(|n| !n.is_empty())
}

/// The name of the job `unit` runs now (journalctl, as root).
pub fn running_job(unit: &str) -> Option<String> {
    let o = crate::sys::capture(
        "journalctl",
        &["-u", unit, "-n", "200", "-o", "cat", "--no-pager"],
    );
    job_name(&o.stdout)
}

/// `<seat dir>/expect.<unit>`: what the job running on `unit` is expected to need (bytes).
pub fn expect_file(unit: &str) -> PathBuf {
    super::seats::dir().join(format!("expect.{unit}"))
}

pub fn read_expect(unit: &str) -> u64 {
    fs::read_to_string(expect_file(unit))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0)
}

/// A job runyard-master watches: its record's key and the most its unit used so far.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    pub key: Option<String>,
    pub peak: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_name_the_repository_and_the_job() {
        assert_eq!(
            key(
                "runyard-runner@example.A.jl.2.service",
                "JETLS (studies) - 1.13 - ubuntu-latest"
            ),
            "example.A.jl\tJETLS (studies) - 1.13 - ubuntu-latest"
        );
        let j = "Listening for Jobs\n2026-12-12 12:16:55Z: Running job: JETLS (studies) - 1.13 - ubuntu-latest\n";
        assert_eq!(
            job_name(j).as_deref(),
            Some("JETLS (studies) - 1.13 - ubuntu-latest")
        );
        assert_eq!(job_name("Listening for Jobs\n"), None);
    }

    #[test]
    fn the_largest_of_the_last_runs_is_expected() {
        let mut b = Book::new();
        for (i, p) in [9, 1, 2, 3, 4, 5].iter().enumerate() {
            record(&mut b, "k", *p, i as u64);
        }
        // 9 was the first of six: no longer kept
        assert_eq!(expected(&b, "k"), 5);
        assert_eq!(expected(&b, "other"), 0);
        for i in 0..(JOBS as u64 + 3) {
            record(&mut b, &format!("j{i}"), 1, 100 + i);
        }
        assert_eq!(b.len(), JOBS);
        assert!(!b.contains_key("k"), "the job seen longest ago goes first");
    }
}
