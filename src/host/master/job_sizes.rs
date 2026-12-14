//! How heavy each job is: what it used at most the last times it ran, by repository and job name
//! (as GitHub names it, matrix values included). runyard-master learns it, so that a job known to
//! grow far beyond its share keeps its room (M1 in runyard_scheduler::memory): another runner does not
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
        let _ = crate::host::write_atomic(&file(var_lib), t.as_bytes(), 0o644);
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

/// A job's name without the runner it asked for: GitHub's runner labels (ubuntu-latest,
/// ubuntu-24.04, macos-*, windows-*, self-hosted) and architectures (x64, arm64), as whole parts
/// between " - " or inside "(..., ...)". So a job keeps its record when a workflow drops the
/// runner from its name, or when the same job runs under another label. Nothing else changes.
pub fn normalize(name: &str) -> String {
    fn runner_word(w: &str) -> bool {
        let w = w.trim().to_ascii_lowercase();
        w == "self-hosted"
            || w == "x64"
            || w == "x86_64"
            || w == "arm64"
            || w == "aarch64"
            || ["ubuntu-", "macos-", "windows-"].iter().any(|p| {
                // GitHub's images: ubuntu-latest, ubuntu-24.04, macos-14-arm64, windows-2025
                w.strip_prefix(p).is_some_and(|r| {
                    !r.contains(' ')
                        && (r.starts_with("latest") || r.starts_with(|c: char| c.is_ascii_digit()))
                })
            })
    }
    let inner = |part: &str| -> String {
        // "test (ubuntu-latest, 1.13)" -> "test (1.13)"
        match (part.find('('), part.rfind(')')) {
            (Some(a), Some(b)) if a < b => {
                let kept: Vec<&str> = part[a + 1..b]
                    .split(',')
                    .map(str::trim)
                    .filter(|w| !runner_word(w))
                    .collect();
                let head = part[..a].trim_end();
                let tail = &part[b + 1..];
                if kept.is_empty() {
                    format!("{head}{tail}")
                } else {
                    format!("{head} ({}){tail}", kept.join(", "))
                }
            }
            _ => part.to_string(),
        }
    };
    let parts: Vec<String> = name
        .split(" - ")
        .filter(|w| !runner_word(w))
        .map(inner)
        .collect();
    let out = parts.join(" - ").trim().to_string();
    if out.is_empty() {
        name.trim().to_string()
    } else {
        out
    }
}

/// Where a job's expected memory came from, said in the journal and kept for status.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// Its own record, `runs` runs.
    Own { runs: usize },
    /// The record of the same job under another name (the runner dropped from it), `runs` runs.
    Renamed { name: String, runs: usize },
    /// No record: the most any job of its repository used.
    Repository,
    /// No record in its repository: half the jobs' budget.
    Unknown,
}

impl Source {
    pub fn describe(&self) -> String {
        match self {
            Source::Own { runs } => format!("its last {runs} run(s)"),
            Source::Renamed { name, runs } => {
                format!("the last {runs} run(s) of \"{name}\", the same job under another name")
            }
            Source::Repository => {
                "no record of it: the most a job of its repository used".to_string()
            }
            Source::Unknown => "no record of its repository: half the jobs' budget".to_string(),
        }
    }
}

/// What a job is counted to need (M1) before it shows its size, and where that came from.
///
/// - Its record (the key itself), else the records whose names are the same without the runner
///   ([`normalize`]): m, the most of n runs.
/// - The prior P: the most any job of the repository used, else half the budget; at most half
///   the budget, so that a light job is not counted as the heaviest of its repository for long.
/// - No record: P (the repository's most, not capped: that is evidence).
/// - n < [`KEEP`] runs: max(1.15 m, m + (P - m) / (n + 1)): while there are few runs the next
///   may well exceed them (with exchangeable runs, by chance 1/(n+1)), so the count leans
///   toward P and moves to m as runs are added. From [`KEEP`] runs: m.
pub fn estimate(b: &Book, key: &str, budget: u64) -> (u64, Source) {
    let (repo, name) = key.split_once('\t').unwrap_or((key, ""));
    let norm = normalize(name);
    let mut peaks: Vec<u64> = vec![];
    let mut source = None;
    if let Some(r) = b.get(key).filter(|r| !r.peaks.is_empty()) {
        peaks.extend(&r.peaks);
        source = Some(Source::Own {
            runs: r.peaks.len(),
        });
    } else {
        let mut other = None;
        for (k, r) in b {
            if let Some((kr, kn)) = k.split_once('\t')
                && kr == repo
                && kn != name
                && normalize(kn) == norm
            {
                peaks.extend(&r.peaks);
                other.get_or_insert_with(|| kn.to_string());
            }
        }
        if let Some(n) = other {
            source = Some(Source::Renamed {
                name: n,
                runs: peaks.len(),
            });
        }
    }
    let repo_most = b
        .iter()
        .filter(|(k, _)| k.split_once('\t').is_some_and(|(r, _)| r == repo))
        .filter_map(|(_, r)| r.peaks.iter().max().copied())
        .max();
    let half = budget / 2;
    let Some(source) = source else {
        return match repo_most {
            Some(m) => (m, Source::Repository),
            None => (half, Source::Unknown),
        };
    };
    let m = peaks.iter().max().copied().unwrap_or(0);
    let n = peaks.len();
    if n >= KEEP {
        return (m, source);
    }
    let prior = repo_most.unwrap_or(half).min(half);
    let margin = m.saturating_add(m.saturating_mul(15) / 100);
    let lean = if prior > m {
        m + (prior - m) / (n as u64 + 1)
    } else {
        0
    };
    (margin.max(lean), source)
}

/// Method E: what the queued jobs of a group are expected to need ([`estimate`], by the records
/// of the repository of `unit`, one of the group's runners), heaviest first.
pub fn queued_needs(b: &Book, unit: &str, names: &[String], budget: u64) -> Vec<u64> {
    let mut v: Vec<u64> = names
        .iter()
        .map(|n| estimate(b, &key(unit, n), budget).0)
        .collect();
    v.sort_unstable_by(|a, b| b.cmp(a));
    v
}

/// Method E for one look of runyard-master: each group's queued jobs ([`queued_needs`], weighed
/// by the records of the repository of the first runner of the group asked about), and how many
/// of them the group's runners already stand for (an idle runner, or one given a seat, stands
/// for the heaviest queued job not yet stood for; one beyond them, for nothing known: 0).
pub struct Queue<'a> {
    book: Book,
    budget: u64,
    known: &'a std::collections::BTreeMap<String, super::demand::Need>,
    needs: std::collections::BTreeMap<String, Vec<u64>>,
    taken: std::collections::BTreeMap<String, usize>,
}

impl<'a> Queue<'a> {
    pub fn new(
        book: Book,
        budget: u64,
        known: &'a std::collections::BTreeMap<String, super::demand::Need>,
    ) -> Self {
        Queue {
            book,
            budget,
            known,
            needs: Default::default(),
            taken: Default::default(),
        }
    }

    /// What the next runner of `unit`'s group stands for (0: nothing known).
    pub fn next(&mut self, unit: &str) -> u64 {
        let g = super::seats::group(unit);
        let (book, budget, known) = (&self.book, self.budget, self.known);
        let needs = self.needs.entry(g.clone()).or_insert_with(|| {
            known
                .get(&g)
                .map(|n| queued_needs(book, unit, &n.names, budget))
                .unwrap_or_default()
        });
        let i = self.taken.get(&g).copied().unwrap_or(0);
        needs.get(i).copied().unwrap_or(0)
    }

    /// `unit` stands for the next queued job of its group; what it stands for is returned.
    pub fn take(&mut self, unit: &str) -> u64 {
        let w = self.next(unit);
        *self.taken.entry(super::seats::group(unit)).or_default() += 1;
        w
    }
}

/// Where runyard-master writes what the queued job an idle runner may take next is expected to
/// need (method E), for M1 and for giving seats up: <seat dir>/queue.<unit>.
pub fn queue_file(unit: &str) -> PathBuf {
    super::seats::dir().join(format!("queue.{unit}"))
}

/// What [`queue_file`] says (0: nothing).
pub fn read_queue(unit: &str) -> u64 {
    fs::read_to_string(queue_file(unit))
        .ok()
        .and_then(|t| t.trim().parse().ok())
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

/// `<seat dir>/name.<unit>`: the name of the job running on `unit`, written by runyard-observe
/// (which reads it from the journal as root) for runyard-scout, which may not read the journal.
pub fn name_file(unit: &str) -> PathBuf {
    super::seats::dir().join(format!("name.{unit}"))
}

pub fn write_name(unit: &str, name: &str) {
    let _ = crate::host::write_atomic(&name_file(unit), format!("{name}\n").as_bytes(), 0o644);
}

pub fn read_name(unit: &str) -> Option<String> {
    let t = crate::instance::read_untrusted(&name_file(unit), 4096).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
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
    /// What it did over time (series.rs).
    pub series: crate::host::observe::series::Series,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_runners_stand_for_the_heaviest_queued_jobs_of_their_repository() {
        let gib = 1u64 << 30;
        let unit = |n: u32| format!("runyard-runner@acme.paper.{n}.service");
        let mut b = Book::new();
        for (name, peak) in [("studies", 12 * gib), ("lint", gib), ("test", 6 * gib)] {
            for _ in 0..KEEP {
                record(&mut b, &key(&unit(1), name), peak, 1);
            }
        }
        let mut known = std::collections::BTreeMap::new();
        known.insert(
            "runyard-runner@acme.paper".to_string(),
            super::super::demand::Need {
                queued: 3,
                names: vec!["lint".into(), "studies".into(), "test".into()],
                ..Default::default()
            },
        );
        let mut q = Queue::new(b, 16 * gib, &known);
        // heaviest first, one per runner; beyond the queued jobs nothing is known
        assert_eq!(q.take(&unit(2)), 12 * gib);
        assert_eq!(q.next(&unit(3)), 6 * gib);
        assert_eq!(q.take(&unit(3)), 6 * gib);
        assert_eq!(q.take(&unit(4)), gib);
        assert_eq!(q.take(&unit(5)), 0);
        // another repository with nothing queued
        assert_eq!(q.next("runyard-runner@acme.other.1.service"), 0);
    }

    const G: u64 = 1 << 30;

    #[test]
    fn names_lose_the_runner_and_nothing_else() {
        for (a, b) in [
            (
                "Pkg.test - Julia 1.13 - ubuntu-latest - x64",
                "Pkg.test - Julia 1.13",
            ),
            ("Forbidden terms - ubuntu-latest - x64", "Forbidden terms"),
            (
                "JETLS (studies) - 1.13 - ubuntu-latest",
                "JETLS (studies) - 1.13",
            ),
            ("Runic - Julia 1.13 - ubuntu-latest", "Runic - Julia 1.13"),
            ("test (ubuntu-24.04, 1.13)", "test (1.13)"),
            ("test (macos-14)", "test"),
            ("build - self-hosted", "build"),
            (
                "Figure links and gray figures",
                "Figure links and gray figures",
            ),
            ("ubuntu-latest", "ubuntu-latest"),
            ("JETLS (studies) - 1.13", "JETLS (studies) - 1.13"),
            ("windows-compat - Julia 1.13", "windows-compat - Julia 1.13"),
            ("build (macos-14-arm64, 1.12)", "build (1.12)"),
        ] {
            assert_eq!(normalize(a), b, "{a}");
            assert_eq!(normalize(&normalize(a)), normalize(a), "idempotent: {a}");
        }
    }

    fn book(rows: &[(&str, &[u64])]) -> Book {
        rows.iter()
            .map(|(k, p)| {
                (
                    k.to_string(),
                    Record {
                        peaks: p.to_vec(),
                        seen: 1,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_job_without_a_record_is_counted_from_the_nearest_one() {
        let budget = 16 * G;
        let b = book(&[
            (
                "o.r\tJETLS (studies) - 1.13 - ubuntu-latest",
                &[12 * G, 10 * G],
            ),
            (
                "o.r\tForbidden terms - ubuntu-latest - x64",
                &[G, G, G, G, G],
            ),
        ]);
        // its own record, five runs: its most
        assert_eq!(
            estimate(&b, "o.r\tForbidden terms - ubuntu-latest - x64", budget),
            (G, Source::Own { runs: 5 })
        );
        // renamed: the same record, found without the runner
        let (n, s) = estimate(&b, "o.r\tForbidden terms", budget);
        assert_eq!(n, G);
        assert!(matches!(s, Source::Renamed { runs: 5, .. }), "{s:?}");
        // few runs: 1.15 times the most, or more toward the repository's most (capped at half)
        let (n, s) = estimate(&b, "o.r\tJETLS (studies) - 1.13", budget);
        assert!(matches!(s, Source::Renamed { runs: 2, .. }));
        assert_eq!(n, 12 * G + 12 * G * 15 / 100);
        // no record: the most of the repository, not capped
        assert_eq!(
            estimate(&b, "o.r\tsomething new", budget),
            (12 * G, Source::Repository)
        );
        // a repository never seen: half the budget
        assert_eq!(
            estimate(&b, "o.other\tPkg.test", budget),
            (8 * G, Source::Unknown)
        );
    }

    #[test]
    fn a_light_job_with_one_run_leans_toward_the_prior_and_less_with_each_run() {
        let budget = 16 * G;
        let mut b = book(&[("o.r\theavy", &[12 * G, 12 * G, 12 * G, 12 * G, 12 * G])]);
        let mut last = u64::MAX;
        for n in 1..=5 {
            b.insert(
                "o.r\tlight".into(),
                Record {
                    peaks: vec![G; n],
                    seen: 1,
                },
            );
            let (e, _) = estimate(&b, "o.r\tlight", budget);
            // never below its own most; the prior is at most half the budget (8 GiB)
            assert!((G..=8 * G).contains(&e), "{n}: {e}");
            assert!(e <= last, "{n}: {e} > {last}");
            last = e;
        }
        assert_eq!(last, G, "from five runs: its most");
        b.insert(
            "o.r\tlight".into(),
            Record {
                peaks: vec![G],
                seen: 1,
            },
        );
        assert_eq!(estimate(&b, "o.r\tlight", budget).0, G + (8 * G - G) / 2);
    }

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
