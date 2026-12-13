//! What each job did over time: runyard-master samples a running job's cgroup every
//! [`EVERY`] seconds (its working set, swap, memory.high, memory pressure and CPU time) and, when
//! the job ends, keeps the series in `/var/lib/runyard/series/<repository>/<job>/<end>.json`, the
//! newest [`KEEP_RUNS`] runs of each job. The records of job_sizes.rs keep only the most a job used;
//! a series shows when it used it and how long memory taken back took, which admission and
//! borrowing can then be compared against (in the simulator) before they are loosened.

use std::fs;
use std::path::{Path, PathBuf};

/// Seconds between two samples of a running job.
pub const EVERY: f64 = 10.0;
/// At most this many samples per run: past it, neighbours are merged (each keeping the larger
/// value, CPU time added), so that a long job keeps its whole run at a coarser step.
pub const MAX_SAMPLES: usize = 2048;
/// Runs kept per job.
pub const KEEP_RUNS: usize = 10;

/// One look at a running job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Sample {
    /// Seconds since the job was first seen.
    pub t: u32,
    /// Working set (memory.current less inactive file cache), MiB.
    pub ws: u32,
    /// memory.swap.current, MiB.
    pub swap: u32,
    /// memory.high, MiB (u32::MAX: none).
    pub high: u32,
    /// Memory pressure, "full avg10", in hundredths of a percent.
    pub psi: u32,
    /// CPU time used since the sample before, ms.
    pub cpu: u32,
}

/// A job's series while it runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Series {
    pub started: f64,
    pub step: u32,
    pub samples: Vec<Sample>,
    last_at: Option<f64>,
    last_cpu_usec: Option<u64>,
}

/// What is kept of one run.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Run {
    /// Repository and job name, as in job_sizes.rs.
    pub key: String,
    /// When the job ended (Unix time).
    pub ended: i64,
    /// Seconds between samples (grows as a long run is merged).
    pub step: u32,
    pub samples: Vec<Sample>,
}

fn mib(b: u64) -> u32 {
    u32::try_from(b / (1 << 20)).unwrap_or(u32::MAX)
}

/// The raw values of one look, from a cgroup (None where a file cannot be read).
#[derive(Debug, Clone, Copy, Default)]
pub struct Look {
    pub ws: u64,
    pub swap: u64,
    pub high: u64,
    pub psi: f64,
    pub cpu_usec: Option<u64>,
}

/// Read a unit's cgroup for a sample.
pub fn look(d: &Path) -> Option<Look> {
    let ws = crate::host::master::share::working_set(d)?;
    Some(Look {
        ws,
        swap: crate::host::master::share::read_bytes(&d.join("memory.swap.current")).unwrap_or(0),
        high: crate::host::master::share::read_bytes(&d.join("memory.high")).unwrap_or(u64::MAX),
        psi: fs::read_to_string(d.join("memory.pressure"))
            .ok()
            .and_then(|t| runyard_scheduler::memory::parse_pressure(&t))
            .unwrap_or(0.0),
        cpu_usec: fs::read_to_string(d.join("cpu.stat")).ok().and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("usage_usec "))
                .and_then(|v| v.trim().parse().ok())
        }),
    })
}

impl Series {
    pub fn new(now: f64) -> Self {
        Series {
            started: now,
            step: EVERY as u32,
            ..Default::default()
        }
    }

    /// Is a sample due at `now`?
    pub fn due(&self, now: f64) -> bool {
        self.last_at.is_none_or(|t| now - t >= f64::from(self.step))
    }

    /// Add a look taken at `now`.
    pub fn add(&mut self, now: f64, l: Look) {
        let cpu = match (self.last_cpu_usec, l.cpu_usec) {
            (Some(a), Some(b)) => u32::try_from(b.saturating_sub(a) / 1000).unwrap_or(u32::MAX),
            _ => 0,
        };
        if l.cpu_usec.is_some() {
            self.last_cpu_usec = l.cpu_usec;
        }
        self.last_at = Some(now);
        self.samples.push(Sample {
            t: (now - self.started).max(0.0) as u32,
            ws: mib(l.ws),
            swap: mib(l.swap),
            high: if l.high == u64::MAX {
                u32::MAX
            } else {
                mib(l.high)
            },
            psi: (l.psi * 100.0).round().clamp(0.0, f64::from(u32::MAX)) as u32,
            cpu,
        });
        if self.samples.len() > MAX_SAMPLES {
            self.samples = merge(&self.samples);
            self.step = self.step.saturating_mul(2);
        }
    }
}

/// Pairs of neighbouring samples made one: the time of the first, the larger of each value,
/// the CPU time of both.
pub fn merge(v: &[Sample]) -> Vec<Sample> {
    v.chunks(2)
        .filter_map(|c| {
            let (first, rest) = c.split_first()?;
            Some(rest.iter().fold(*first, |a, b| Sample {
                t: a.t,
                ws: a.ws.max(b.ws),
                swap: a.swap.max(b.swap),
                high: a.high.max(b.high),
                psi: a.psi.max(b.psi),
                cpu: a.cpu.saturating_add(b.cpu),
            }))
        })
        .collect()
}

pub fn dir(var_lib: &Path) -> PathBuf {
    var_lib.join("series")
}

/// A path element from any text: letters, digits, `.`, `-` and `_` kept, the rest `_`, at most
/// 80 characters, and a hash of the whole text so that two names never share a directory.
pub fn element(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let clean: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let clean = clean.trim_start_matches('.');
    format!("{clean}-{:08x}", h as u32)
}

/// Where the runs of a job (key `repo\tname`) are kept.
pub fn job_dir(var_lib: &Path, key: &str) -> PathBuf {
    let (repo, name) = key.split_once('\t').unwrap_or((key, ""));
    dir(var_lib).join(element(repo)).join(element(name))
}

/// Keep a finished run; the oldest runs past [`KEEP_RUNS`] go.
pub fn keep(var_lib: &Path, key: &str, ended: i64, s: &Series) -> Result<PathBuf, String> {
    let d = job_dir(var_lib, key);
    fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let run = Run {
        key: key.to_string(),
        ended,
        step: s.step,
        samples: s.samples.clone(),
    };
    let text = serde_json::to_string(&run).map_err(|e| e.to_string())?;
    let f = d.join(format!("{ended}.json"));
    crate::host::write_atomic(&f, text.as_bytes(), 0o644)
        .map_err(|e| format!("{}: {e}", f.display()))?;
    let mut runs: Vec<(i64, PathBuf)> = fs::read_dir(&d)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    n.strip_suffix(".json")
                        .and_then(|x| x.parse().ok())
                        .map(|t| (t, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    runs.sort();
    let extra = runs.len().saturating_sub(KEEP_RUNS);
    for (_, p) in runs.into_iter().take(extra) {
        let _ = fs::remove_file(p);
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(ws_mib: u64, cpu_ms: u64) -> Look {
        Look {
            ws: ws_mib << 20,
            swap: 0,
            high: u64::MAX,
            psi: 0.5,
            cpu_usec: Some(cpu_ms * 1000),
        }
    }

    #[test]
    fn a_series_samples_at_its_step_and_merges_a_long_run() {
        let mut s = Series::new(100.0);
        assert!(s.due(100.0));
        s.add(100.0, look(10, 1000));
        assert!(!s.due(105.0));
        assert!(s.due(110.0));
        s.add(110.0, look(30, 1500));
        assert_eq!(
            s.samples[1],
            Sample {
                t: 10,
                ws: 30,
                swap: 0,
                high: u32::MAX,
                psi: 50,
                cpu: 500
            }
        );
        // a long run keeps its whole length, at a coarser step, with its most and its CPU time
        let mut t = 120.0;
        let mut cpu = 1500;
        while s.samples.len() < MAX_SAMPLES {
            cpu += 100;
            s.add(t, look(20, cpu));
            t += 10.0;
        }
        let total: u64 = s.samples.iter().map(|x| u64::from(x.cpu)).sum();
        s.add(t, look(5, cpu + 100));
        assert_eq!(s.samples.len(), MAX_SAMPLES / 2 + 1);
        assert_eq!(s.step, 20);
        assert_eq!(s.samples[0].ws, 30);
        assert_eq!(
            s.samples.iter().map(|x| u64::from(x.cpu)).sum::<u64>(),
            total + 100
        );
        assert_eq!(s.samples.last().map(|x| x.t), Some((t - 100.0) as u32));
    }

    #[test]
    fn each_job_keeps_its_newest_runs_in_a_directory_of_its_own() {
        let var = std::env::temp_dir().join(format!("runyard-series-{}", std::process::id()));
        let _ = fs::remove_dir_all(&var);
        let mut s = Series::new(0.0);
        s.add(0.0, look(10, 0));
        for i in 0..(KEEP_RUNS as i64 + 3) {
            keep(&var, "acme.paper\tJETLS (src) / 1.13", 1000 + i, &s)
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let d = job_dir(&var, "acme.paper\tJETLS (src) / 1.13");
        assert!(d.starts_with(dir(&var)));
        let name = d
            .file_name()
            .map(|x| x.to_string_lossy().to_string())
            .unwrap_or_default();
        assert!(name.starts_with("JETLS__src____1.13-"), "{name}");
        let mut left: Vec<String> = fs::read_dir(&d)
            .unwrap_or_else(|e| panic!("{e}"))
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(left.len(), KEEP_RUNS);
        assert_eq!(left[0], "1003.json");
        let run: Run =
            serde_json::from_str(&fs::read_to_string(d.join("1012.json")).unwrap_or_default())
                .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run.key, "acme.paper\tJETLS (src) / 1.13");
        assert_eq!(run.samples.len(), 1);
        // a name that would climb out, or that differs only in its odd characters, does not
        assert_ne!(element("a/b"), element("a?b"));
        assert!(!element("../x").starts_with('.'));
        let _ = fs::remove_dir_all(&var);
    }
}
