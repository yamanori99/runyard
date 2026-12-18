//! What one seat gets of this host: memory, and optionally CPU. The host enforces it with the
//! cgroup of the runner unit; a workflow does not have to ask for it and cannot exceed it.
//!
//! Memory is shared with a promise (0.18; the rules M1-M4 are in runyard_scheduler::memory): each
//! seat has a share, (host memory - reserve) / seats by default (`memory-per-job auto`).
//! A job may use more while the others do not need theirs, up to the whole budget. When they do,
//! runyard-master lowers the memory.high of the jobs beyond their shares (they are slowed), and
//! only if memory stays short stops the job furthest beyond its share: never one within it.
//! Before 0.18 the share was a fixed MemoryMax.
//!
//! What can be shared is shared by weight, in the unit file: CPU (CPUWeight) and disk I/O
//! (IOWeight) are the same for every runner, so a job alone may use the whole host and jobs that
//! compete get even shares. Tasks are limited per runner (TasksMax).
//!
//! The limits are set when a runner takes its seat (`host seat-check`, the unit's ExecCondition, as
//! root), with `systemctl set-property --runtime`: they follow the settings and the number of
//! seats in effect at that moment and need no file per unit. A runner that is online keeps the
//! share it got until it next takes a seat.
use crate::host::observe::look::Observation;
use crate::sys::{self, Conf};
use runyard_scheduler::fresh::Fresh;
use runyard_scheduler::memory as rule;
pub use runyard_scheduler::memory::{
    GIB, Job, MIN_USEFUL, Memory, Share, compute, describe, parse_memory, properties,
};
use std::fs;
use std::path::{Path, PathBuf};

/// MemTotal of this host in bytes (0 if it cannot be read).
pub fn memory_total() -> u64 {
    let f = crate::host::test_env("RUNYARD_MEMINFO").unwrap_or_else(|| "/proc/meminfo".into());
    fs::read_to_string(f)
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("MemTotal:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        })
        .map_or(0, |kib| kib.saturating_mul(1024))
}

/// The setting of a host's file (a value that does not parse counts as the default; `doctor`
/// reports it).
pub fn setting(conf: &Conf) -> Memory {
    conf.values
        .get("RUNYARD_MEMORY_PER_JOB")
        .and_then(|v| parse_memory(v))
        .unwrap_or(Memory::Auto)
}

/// The share of a seat on this host, from its settings.
pub fn of_host(conf: &Conf) -> Share {
    compute(
        setting(conf),
        memory_total(),
        super::enabled(conf),
        &crate::config::tuning(conf),
    )
}

/// Keep the host up whatever the jobs do (runyard_scheduler::memory::slice_limits): runyard.slice, the
/// parent of every runner and of runyard's own services, gets its limits when they are not
/// already in force. Returned: what changed, for the journal (None: nothing to do, or it could
/// not be changed; a failure is said).
pub fn guard_host(conf: &Conf) -> Option<String> {
    let (seats, tuning) = (super::enabled(conf), crate::config::tuning(conf));
    let want = rule::slice_properties(memory_total(), seats, &tuning);
    let shown = sys::capture(
        "systemctl",
        &[
            "show",
            "-p",
            "MemoryMax",
            "-p",
            "MemorySwapMax",
            "runyard.slice",
        ],
    );
    if shown.ok && want.iter().all(|w| shown.stdout.lines().any(|l| l == w)) {
        return None;
    }
    let mut args = vec!["set-property", "--runtime", "runyard.slice"];
    args.extend(want.iter().map(String::as_str));
    let r = sys::capture("systemctl", &args);
    Some(if r.ok {
        match rule::slice_limits(memory_total(), seats, &tuning) {
            Some((max, swap)) => format!(
                "runyard.slice (every runner and runyard's services) may use {:.1} GiB of the host's {:.1} GiB, {:.1} GiB of swap; the rest stays for the OS, whatever the jobs do",
                max as f64 / GIB as f64,
                memory_total() as f64 / GIB as f64,
                swap as f64 / GIB as f64
            ),
            None => "runyard.slice: the host's memory is not known; no limit".into(),
        }
    } else {
        format!(
            "runyard.slice could not be limited, the host is not protected from its jobs: systemctl set-property: {}",
            r.stderr.trim()
        )
    })
}

/// How much the runners' tasks waited for CPU over the last minute, in percent (runyard.slice's
/// cpu.pressure, "some avg60"; None where the kernel does not report it).
pub fn cpu_pressure() -> Option<f64> {
    fs::read_to_string(cgroup_root().join("runyard.slice").join("cpu.pressure"))
        .ok()
        .and_then(|t| runyard_scheduler::cpu::parse_pressure(&t))
}

/// MemAvailable of this host in bytes (None if it cannot be read).
pub fn memory_available() -> Option<u64> {
    let f = crate::host::test_env("RUNYARD_MEMINFO").unwrap_or_else(|| "/proc/meminfo".into());
    fs::read_to_string(f).ok().and_then(|t| {
        t.lines().find_map(|l| {
            l.strip_prefix("MemAvailable:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
                .map(|k| k.saturating_mul(1024))
        })
    })
}

fn cgroup_root() -> PathBuf {
    PathBuf::from(
        crate::host::test_env("RUNYARD_CGROUP_ROOT").unwrap_or_else(|| "/sys/fs/cgroup".into()),
    )
}

/// The cgroup directory of a unit (cgroup v2), if it has one now.
pub fn unit_cgroup(unit: &str) -> Option<PathBuf> {
    let o = sys::capture(
        "systemctl",
        &["show", "-p", "ControlGroup", "--value", unit],
    );
    let rel = o.stdout.trim().trim_start_matches('/').to_string();
    (!rel.is_empty() && !rel.contains("..")).then(|| cgroup_root().join(rel))
}

/// A cgroup's memory file as bytes ("max" is unlimited).
pub fn read_bytes(p: &Path) -> Option<u64> {
    let t = fs::read_to_string(p).ok()?;
    match t.trim() {
        "max" => Some(u64::MAX),
        v => v.parse().ok(),
    }
}

/// What a cgroup uses and cannot give back at once: memory.current less the file cache the kernel
/// would drop first (inactive_file in memory.stat), the "working set". memory.current alone counts
/// every file a job read, and would make a job look far bigger than the memory it needs.
pub fn working_set(d: &Path) -> Option<u64> {
    let current = read_bytes(&d.join("memory.current"))?;
    let inactive = fs::read_to_string(d.join("memory.stat"))
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("inactive_file ")
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
        })
        .unwrap_or(0);
    Some(current.saturating_sub(inactive))
}

/// The memory of the online runners (their jobs), where the kernel reports it; a unit without
/// a readable memory.current (no memory controller) is left out.
pub fn observe(units: &[String], pressure: f64) -> Vec<Job> {
    units
        .iter()
        .filter_map(|u| {
            let d = unit_cgroup(u)?;
            let busy = busy(&d);
            Some(Job {
                unit: u.clone(),
                current: working_set(&d)?,
                high: read_bytes(&d.join("memory.high"))?,
                busy,
                expected: if busy {
                    super::job_sizes::read_expect(u)
                } else {
                    super::job_sizes::read_queue(u)
                },
                waiting: waiting(&d, pressure),
            })
        })
        .collect()
}

/// Do the tasks of this cgroup wait for memory: is its memory pressure `pressure` percent or
/// more (the setting `memory-stop-pressure`)?
pub fn waiting(d: &Path, pressure: f64) -> bool {
    fs::read_to_string(d.join("memory.pressure"))
        .ok()
        .and_then(|t| rule::parse_pressure(&t))
        .is_some_and(|p| p >= pressure)
}

/// Does a job run in this runner unit (its cgroup directory): is Runner.Worker there?
pub fn busy(d: &std::path::Path) -> bool {
    [
        d.to_path_buf(),
        d.join(super::job_cgroup::LISTENER),
        d.join(super::job_cgroup::JOB),
    ]
    .iter()
    .any(|g| {
        super::job_cgroup::procs_in(g)
            .iter()
            .any(|(_, _, c)| c == "Runner.Worker")
    })
}

/// Where runyard-master records why it stopped a runner's job, for the job-completed hook:
/// <seat dir>/stopped.<unit>, "<pid of Runner.Worker>\n<reason>".
pub fn stopped_file(unit: &str) -> std::path::PathBuf {
    super::seats::dir().join(format!("stopped.{unit}"))
}

/// M1: may a runner go online now, given the online ones (`others`), on what runyard-observe saw
/// last (only a fresh look gets here)? Ok when memory is not divided or was not read. Also the disk: the free space a job needs to start
/// (runyard_scheduler::disk).
pub fn admission(conf: &Conf, seen: &Fresh<Observation>, others: &[String]) -> Result<(), String> {
    admission_for(conf, seen, others, &[], 0)
}

/// M1 with method E: may a runner whose next job is expected to need `next` go online, given
/// the online runners `others` and the runners `starting` (given a seat, not online yet), each
/// with what its next job is expected to need? A share at least is counted for each.
pub fn admission_for(
    conf: &Conf,
    seen: &Fresh<Observation>,
    others: &[String],
    starting: &[(String, u64)],
    next: u64,
) -> Result<(), String> {
    if let Some(free) = seen.disk_free {
        runyard_scheduler::disk::admit(free, conf.min_free_gib_at(Path::new(&conf.runner_root())))?;
    }
    let s = of_host(conf);
    let (Some(share), Some(budget), Some(avail)) = (s.memory, s.budget, seen.memory_available)
    else {
        return Ok(());
    };
    let mut jobs = seen.jobs(others);
    jobs.extend(starting.iter().map(|(u, w)| Job {
        unit: u.clone(),
        current: 0,
        high: budget,
        busy: false,
        waiting: false,
        expected: *w,
    }));
    rule::admit_one(avail, budget, &jobs, share, next)
}

/// Give `unit` its share (as root, when it takes its seat), with the memory.high M2 allows next
/// to the online runners `others`. A failure is returned for the journal; the runner goes online
/// all the same, with the limit of its unit file.
pub fn apply(unit: &str, conf: &Conf, others: &[String]) -> Result<Share, String> {
    let s = of_host(conf);
    let high = match (s.memory, s.budget) {
        (Some(share), Some(budget)) => {
            let mut jobs = observe(others, crate::config::tuning(conf).memory_stop_pressure);
            jobs.push(Job {
                unit: unit.to_string(),
                current: 0,
                high: budget,
                busy: false,
                waiting: false,
                expected: 0,
            });
            Some(
                rule::highs(&jobs, share, budget)
                    .into_iter()
                    .find(|(u, _)| u == unit)
                    .map_or(budget, |(_, v)| v),
            )
        }
        _ => None,
    };
    let mut props = properties(&s, high);
    props.push(format!(
        "TasksMax={}",
        crate::config::tuning(conf).tasks_per_job
    ));
    let mut args = vec!["set-property", "--runtime", unit];
    args.extend(props.iter().map(String::as_str));
    let o = sys::capture("systemctl", &args);
    if o.ok {
        Ok(s)
    } else {
        Err(format!(
            "systemctl set-property {unit} failed: {}",
            o.stderr.trim()
        ))
    }
}

/// The cgroup directory of this process (cgroup v2), for the job hooks: they run inside the
/// runner unit's cgroup.
fn own_cgroup() -> Option<std::path::PathBuf> {
    if let Some(d) = crate::host::test_env("RUNYARD_CGROUP_DIR") {
        return Some(d.into());
    }
    let t = fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = t.lines().find_map(|l| l.strip_prefix("0::"))?;
    let own = std::path::Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
    // in a runner unit split by 0.18, the limits and counters are the unit's
    Some(super::job_cgroup::unit_of(&own).to_path_buf())
}

/// The name of this process's runner unit (for the job hooks).
pub fn own_unit() -> Option<String> {
    if let Some(u) = crate::host::test_env("RUNYARD_TEST_UNIT") {
        return Some(u);
    }
    own_cgroup()?
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
}

/// The memory limit in force for this process's unit, in bytes (None: no limit, or unknown).
pub fn own_memory_limit() -> Option<u64> {
    read_bytes(&own_cgroup()?.join("memory.max")).filter(|b| *b != u64::MAX)
}

/// The share kept for this process's unit (memory.low), in bytes (None: none, or unknown).
pub fn own_memory_share() -> Option<u64> {
    read_bytes(&own_cgroup()?.join("memory.low")).filter(|b| *b > 0 && *b != u64::MAX)
}

// ---- runyard-master's part: M2, M3, M4 ---------------------------------------------------------

/// What runyard-master remembers between looks.
#[derive(Default)]
pub struct Watch {
    /// Since when (uptime) a job within its share has waited for memory.
    stalled_since: Option<f64>,
    /// When it last stopped a job (one at a time, then a minute for the memory to come back).
    last_stop: Option<f64>,
    /// The runners whose job is slowed (M3: memory.high below what it uses), said once each way.
    slowed: std::collections::BTreeSet<String>,
}

/// One look: memory.high of each online runner (M2, M3), and when a job within its share has
/// waited for memory for a while, the job furthest beyond its share is stopped (M4). A job that
/// runs alone, or beside idle runners only, is neither slowed nor stopped.
pub fn tick(conf: &Conf, online: &[String], w: &mut Watch, out: &mut dyn crate::host::Out) {
    forget_stopped(online);
    let s = of_host(conf);
    let (Some(share), Some(budget)) = (s.memory, s.budget) else {
        w.stalled_since = None;
        return;
    };
    let tuning = crate::config::tuning(conf);
    let jobs = observe(online, tuning.memory_stop_pressure);
    if jobs.is_empty() {
        w.stalled_since = None;
        return;
    }
    for (u, v) in rule::highs(&jobs, share, budget) {
        let _ = sys::capture(
            "systemctl",
            &["set-property", "--runtime", &u, &format!("MemoryHigh={v}")],
        );
        let Some(j) = jobs.iter().find(|j| j.unit == u) else {
            continue;
        };
        let gib = |b: u64| b as f64 / GIB as f64;
        if j.busy && v < j.current && w.slowed.insert(u.clone()) {
            out.line(&format!(
                "{u}: its job is slowed{}: it uses {:.1} GiB, beyond its share of {:.1} GiB, and the other jobs need their shares; memory.high now {:.1} GiB",
                crate::host::clerk::job_link::about(&u),
                gib(j.current),
                gib(share),
                gib(v)
            ));
        } else if v >= j.current && w.slowed.remove(&u) {
            out.line(&format!(
                "{u}: its job is no longer slowed{} (memory.high {:.1} GiB)",
                crate::host::clerk::job_link::about(&u),
                gib(v)
            ));
        }
    }
    w.slowed
        .retain(|u| jobs.iter().any(|j| &j.unit == u && j.busy));
    let starved: Vec<&Job> = jobs.iter().filter(|j| rule::starved(j, share)).collect();
    if starved.is_empty() {
        w.stalled_since = None;
        return;
    }
    let now = crate::host::uptime();
    let since = *w.stalled_since.get_or_insert(now);
    if w.last_stop.is_some_and(|t| now - t < 60.0) {
        return;
    }
    // the last resort: only when the jobs' budget is nearly used up (runyard.slice)
    let used = working_set(&cgroup_root().join("runyard.slice")).unwrap_or(0);
    let Some(v) = rule::victim(
        &jobs,
        share,
        now - since,
        rule::short(budget, used),
        tuning.memory_stop_after,
    ) else {
        return;
    };
    let gib = |b: u64| b as f64 / GIB as f64;
    let waiting: Vec<String> = starved
        .iter()
        .map(|j| {
            format!(
                "{} ({:.1} GiB{})",
                crate::instance::display_of_unit(&j.unit),
                gib(j.current),
                crate::host::clerk::job_link::load(&j.unit)
                    .map_or(String::new(), |r| format!(", {}", r.url()))
            )
        })
        .collect();
    let job = crate::host::clerk::job_link::load(&v.unit);
    let reason = format!(
        "runyard stopped the steps of this job{} because the host ran out of memory for its jobs: the job used {:.1} GiB, {:.1} GiB beyond the {:.1} GiB this host keeps for each job, while {} other job(s) within their share waited for memory for {:.0} s. Re-run it: runyard now knows how much this job uses and keeps room for it",
        job.as_ref()
            .map_or(String::new(), |j| format!(" ({})", j.link())),
        gib(v.current),
        gib(v.current - share),
        gib(share),
        starved.len(),
        now - since
    );
    let worker = super::job_cgroup::worker_of(&v.unit);
    let _ = fs::write(
        stopped_file(&v.unit),
        format!("{}\n{reason}\n", worker.unwrap_or(0)),
    );
    let n = stop_job(&v.unit);
    w.last_stop = Some(now);
    w.stalled_since = None;
    out.line(&format!(
        "{}: stopped the steps of its job{} ({n} process(es)), Runner.Worker kept to report it: it used {:.1} GiB of memory, {:.1} GiB beyond its share of {:.1} GiB, while {} waited for memory for {:.0} s. The runner stays online",
        v.unit,
        crate::host::clerk::job_link::about(&v.unit),
        gib(v.current),
        gib(v.current - share),
        gib(share),
        waiting.join(", "),
        now - since
    ));
}

/// A record of a stopped job outlives its job only until runyard-master's next look after it.
fn forget_stopped(online: &[String]) {
    let Ok(rd) = fs::read_dir(super::seats::dir()) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(unit) = name.strip_prefix("stopped.") else {
            continue;
        };
        let pid: i32 = fs::read_to_string(e.path())
            .unwrap_or_default()
            .lines()
            .next()
            .and_then(|l| l.trim().parse().ok())
            .unwrap_or(0);
        if !online.iter().any(|u| u == unit) || super::job_cgroup::worker_of(unit) != Some(pid) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// The processes of a unit to stop to end its job but keep the runner: all but the main process
/// and the chain from it to Runner.Listener (with runsvc.sh, node lies between). Runner.Worker
/// and whatever the job started, even if it left its parent, go. (pid, ppid, comm) of the unit's
/// processes.
pub fn to_stop(procs: &[(i32, i32, String)], main: i32) -> Vec<i32> {
    let comm = |p: i32| procs.iter().find(|(q, _, _)| *q == p).map(|x| x.2.as_str());
    let parent = |p: i32| procs.iter().find(|(q, _, _)| *q == p).map(|x| x.1);
    // keep a listener only if its parents lead to the main process without passing a worker (a
    // job's process can take any name, but not that place)
    let mut keep: Vec<i32> = vec![main];
    for (l, _, c) in procs {
        if c != "Runner.Listener" {
            continue;
        }
        let mut chain = vec![*l];
        let mut p = *l;
        let mut ok = false;
        for _ in 0..procs.len() {
            match parent(p) {
                Some(pp) if pp == main => {
                    ok = true;
                    break;
                }
                Some(pp) if comm(pp).is_some_and(|c| c != "Runner.Worker") => {
                    chain.push(pp);
                    p = pp;
                }
                _ => break,
            }
        }
        if ok || *l == main {
            keep.extend(chain);
        }
    }
    procs
        .iter()
        .map(|(p, _, _)| *p)
        .filter(|p| !keep.contains(p))
        .collect()
}

fn stop_job(unit: &str) -> usize {
    // a unit split by 0.18: its job, all of it, apart from the listener
    if let Some(n) = super::job_cgroup::kill_job(unit) {
        return n;
    }
    let Some(d) = unit_cgroup(unit) else { return 0 };
    let main: i32 = sys::capture("systemctl", &["show", "-p", "MainPID", "--value", unit])
        .stdout
        .trim()
        .parse()
        .unwrap_or(0);
    let procs: Vec<(i32, i32, String)> = fs::read_to_string(d.join("cgroup.procs"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse::<i32>().ok())
        .filter_map(|pid| {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // pid (comm) state ppid ...; comm may hold spaces and parentheses
            let (head, rest) = stat.rsplit_once(')')?;
            let comm = head.split_once('(')?.1.to_string();
            let ppid = rest.split_whitespace().nth(1)?.parse().ok()?;
            Some((pid, ppid, comm))
        })
        .collect();
    if main <= 0 {
        return 0;
    }
    let victims = to_stop(&procs, main);
    for p in &victims {
        // SAFETY: kill(2) with a pid read from the unit's cgroup and a valid signal.
        unsafe {
            libc::kill(*p, libc::SIGKILL);
        }
    }
    victims.len()
}

/// How many processes of this unit the kernel has killed for lack of memory since it started.
pub fn own_oom_kills() -> Option<u64> {
    fs::read_to_string(own_cgroup()?.join("memory.events"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill "))?
        .trim()
        .parse()
        .ok()
}

/// One line for `status` and `doctor`, and whether it needs attention: a share too small to be
/// of use, or fixed shares that together exceed the host's memory.
pub fn report(conf: &Conf) -> (bool, String) {
    let mem = setting(conf);
    let total = memory_total();
    let seats = super::enabled(conf);
    let s = compute(mem, total, seats, &crate::config::tuning(conf));
    let mut text = describe(&s);
    let mut warn = false;
    if let Some(b) = s.memory {
        if b < MIN_USEFUL {
            warn = true;
            text.push_str(
                ". That is little for a job: lower max-concurrent-jobs, or set memory-per-job",
            );
        }
        if let (Memory::Fixed(_), Some(n)) = (mem, seats)
            && total > 0
            && b.saturating_mul(u64::from(n)) > total
        {
            warn = true;
            text.push_str(&format!(
                ". {n} jobs of that size need more than the {:.1} GiB of this host: jobs can be killed for lack of memory",
                total as f64 / GIB as f64
            ));
        }
    } else if mem == Memory::Auto {
        text.push_str(" (memory-per-job auto divides only with a limit on concurrent jobs)");
    }
    (warn, text)
}

#[cfg(test)]
mod tests {
    use super::to_stop;

    #[test]
    fn a_jobs_size_leaves_out_the_file_cache_the_kernel_drops_first() {
        let d = std::env::temp_dir().join(format!("runyard-ws-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        let gib = 1u64 << 30;
        let _ = std::fs::write(d.join("memory.current"), (12 * gib).to_string());
        let _ = std::fs::write(
            d.join("memory.stat"),
            format!(
                "anon {}\nfile {}\ninactive_file {}\n",
                7 * gib,
                5 * gib,
                4 * gib
            ),
        );
        assert_eq!(super::working_set(&d), Some(8 * gib));
        let _ = std::fs::remove_file(d.join("memory.stat"));
        assert_eq!(super::working_set(&d), Some(12 * gib));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn p(pid: i32, ppid: i32, comm: &str) -> (i32, i32, String) {
        (pid, ppid, comm.to_string())
    }

    #[test]
    fn a_job_is_stopped_and_its_runner_kept() {
        // started directly: the listener is the main process
        let procs = [
            p(10, 1, "Runner.Listener"),
            p(20, 10, "Runner.Worker"),
            p(30, 20, "bash"),
            p(31, 30, "julia"),
            p(40, 1, "julia"), // left its parent
        ];
        assert_eq!(to_stop(&procs, 10), vec![20, 30, 31, 40]);
        // runsvc.sh: bash, node, listener are kept
        let procs = [
            p(5, 1, "runsvc.sh"),
            p(6, 5, "node"),
            p(10, 6, "Runner.Listener"),
            p(20, 10, "Runner.Worker"),
            p(30, 20, "bash"),
        ];
        assert_eq!(to_stop(&procs, 5), vec![20, 30]);
        // a job's process named like the listener does not keep a worker: only its own chain
        let procs = [
            p(10, 1, "Runner.Listener"),
            p(20, 10, "Runner.Worker"),
            p(30, 20, "Runner.Listener"),
        ];
        assert_eq!(to_stop(&procs, 10), vec![20, 30]);
    }
}
