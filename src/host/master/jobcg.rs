//! Inside a runner's unit, its job apart from its listener (0.18).
//!
//! The runner unit delegates its cgroup (Delegate=yes) and systemd starts the listener in the
//! subgroup `listener` (DelegateSubgroup=listener). runyard-master, as root, keeps a subgroup
//! `job` and moves into it, every look, whatever the listener started (Runner.Worker and all the
//! job's processes, also those that left their parents). So:
//!
//! - when the kernel kills for lack of memory in the unit, it kills the job, all of it
//!   (memory.oom.group of `job`), and the listener stays: the runner keeps its session with
//!   GitHub and reports the job as failed (OOMPolicy=continue: systemd does not stop the unit);
//! - the listener's memory is protected from reclaim while a job uses the rest of the share
//!   (memory.low of `listener`);
//! - M4 stops a job's steps by killing `job` (cgroup.kill) with Runner.Worker moved out first,
//!   so that the worker reports the failure and the reason reaches the job's log.
//!
//! The job cannot change any of this: the unit's cgroup files are read-only inside it
//! (ProtectControlGroups=yes), and `job` belongs to root. A process the job starts before the
//! runyard-master's next look (within 2 s) is in `listener` until then, still under the unit's
//! limits.

use crate::host::master::share::{to_stop, unit_cgroup};
use crate::sys;
use std::fs;
use std::path::Path;

pub const LISTENER: &str = "listener";
pub const JOB: &str = "job";

/// The listener's memory kept from reclaim while its job uses the rest of the share.
pub const LISTENER_LOW: u64 = 256 << 20;

/// (pid, ppid, comm) of the processes in a cgroup directory.
pub fn procs_in(d: &Path) -> Vec<(i32, i32, String)> {
    fs::read_to_string(d.join("cgroup.procs"))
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
        .collect()
}

fn main_pid(unit: &str) -> i32 {
    sys::capture("systemctl", &["show", "-p", "MainPID", "--value", unit])
        .stdout
        .trim()
        .parse()
        .unwrap_or(0)
}

fn write_if_differs(path: &Path, value: &str) {
    if path.exists()
        && fs::read_to_string(path)
            .map(|t| t.trim().to_string())
            .ok()
            .as_deref()
            != Some(value)
    {
        let _ = fs::write(path, value);
    }
}

/// Keep the unit's job apart from its listener: create `job` with its settings, and move into
/// it every process of `listener` but the listener itself (the main process and the chain from
/// it to Runner.Listener). The number of processes moved; 0 for a unit not split (a runner unit
/// before 0.18, or one not running).
pub fn place(unit: &str) -> usize {
    match unit_cgroup(unit) {
        Some(d) => place_at(unit, &d),
        None => 0,
    }
}

/// [`place`] with the unit's cgroup directory known.
pub fn place_at(unit: &str, d: &Path) -> usize {
    let listener = d.join(LISTENER);
    if !listener.is_dir() {
        return 0;
    }
    let job = d.join(JOB);
    if !job.is_dir() && fs::create_dir(&job).is_err() {
        return 0;
    }
    // the controllers the unit has, for its subgroups (systemd may have done it already)
    let have = fs::read_to_string(d.join("cgroup.controllers")).unwrap_or_default();
    let on = fs::read_to_string(d.join("cgroup.subtree_control")).unwrap_or_default();
    for c in ["memory", "pids"] {
        let has = |t: &str| t.split_whitespace().any(|x| x == c);
        if has(&have) && !has(&on) {
            let _ = fs::write(d.join("cgroup.subtree_control"), format!("+{c}"));
        }
    }
    write_if_differs(&job.join("memory.oom.group"), "1");
    write_if_differs(&listener.join("memory.low"), &LISTENER_LOW.to_string());
    let here = procs_in(&listener);
    if here.len() <= 1 {
        // the listener alone (the common case between jobs): nothing to ask systemd
        return 0;
    }
    let main = main_pid(unit);
    if main <= 0 {
        return 0;
    }
    let mut moved = 0;
    for p in to_stop(&here, main) {
        if fs::write(job.join("cgroup.procs"), p.to_string()).is_ok() {
            moved += 1;
        }
    }
    moved
}

/// The pid of the unit's Runner.Worker, if a job runs there.
pub fn worker_of(unit: &str) -> Option<i32> {
    let d = unit_cgroup(unit)?;
    [d.clone(), d.join(LISTENER), d.join(JOB)]
        .iter()
        .flat_map(|g| procs_in(g))
        .find(|(_, _, c)| c == "Runner.Worker")
        .map(|(p, _, _)| p)
}

/// Processes of a job that ending its steps keeps: Runner.Worker, which then reports the failure
/// to GitHub, runs the steps that run always and the job-completed hook; and runyard's own helper
/// of the job (the job slot's holder).
fn kept(comm: &str) -> bool {
    comm == "Runner.Worker" || comm == "runyard"
}

/// End the steps of the job of a split unit, all of their processes at once, and keep
/// Runner.Worker: `job` is frozen (nothing new can start in it), the worker is moved out to
/// `listener` (where it thaws; runyard-master's next look moves it back), and the rest is killed
/// (cgroup.kill). The step fails with exit code 137 in the job's log. None for a unit not split.
pub fn kill_job(unit: &str) -> Option<usize> {
    let d = unit_cgroup(unit)?;
    if !d.join(LISTENER).is_dir() {
        return None;
    }
    place(unit);
    let job = d.join(JOB);
    let froze = fs::write(job.join("cgroup.freeze"), "1").is_ok();
    if froze {
        for _ in 0..50 {
            let frozen = fs::read_to_string(job.join("cgroup.events"))
                .unwrap_or_default()
                .lines()
                .any(|l| l.trim() == "frozen 1");
            if frozen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    let mut n = 0;
    for (pid, _, comm) in procs_in(&job) {
        if kept(&comm) {
            let _ = fs::write(d.join(LISTENER).join("cgroup.procs"), pid.to_string());
        } else {
            n += 1;
        }
    }
    let killed = fs::write(job.join("cgroup.kill"), "1").is_ok();
    if froze {
        let _ = fs::write(job.join("cgroup.freeze"), "0");
    }
    killed.then_some(n)
}

/// The processes (pid, comm) a finished job left in `job`: those no process of the listener
/// started, directly or through others (a job's process that outlived its parent is given to
/// PID 1). None while a Runner.Worker is in the unit, so a running job's are never counted.
pub fn leftovers(unit: &str) -> Vec<(i32, String)> {
    let Some(d) = unit_cgroup(unit) else {
        return vec![];
    };
    if !d.join(LISTENER).is_dir() || super::share::busy(&d) {
        return vec![];
    }
    let listener: Vec<i32> = procs_in(&d.join(LISTENER)).iter().map(|x| x.0).collect();
    procs_in(&d.join(JOB))
        .into_iter()
        .filter(|(pid, _, _)| !started_by(*pid, &listener))
        .map(|(pid, _, comm)| (pid, comm))
        .collect()
}

/// Is one of `ancestors` the parent of `pid`, or its parent's parent, and so on?
fn started_by(pid: i32, ancestors: &[i32]) -> bool {
    let mut p = pid;
    // (a bound, in case /proc changes under us into a loop)
    for _ in 0..64 {
        let Some(pp) = parent(p) else {
            return false;
        };
        if ancestors.contains(&pp) {
            return true;
        }
        if pp <= 1 {
            return false;
        }
        p = pp;
    }
    false
}

fn parent(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// End what a finished job left behind (SIGKILL to each of `left`, as leftovers gave them). The
/// number ended.
pub fn end_leftovers(left: &[(i32, String)]) -> usize {
    left.iter()
        // SAFETY: kill(2) with a pid read from the unit's `job` cgroup and a valid signal.
        .filter(|(pid, _)| *pid > 1 && unsafe { libc::kill(*pid, libc::SIGKILL) } == 0)
        .count()
}

/// For a process inside a runner unit: its unit's cgroup (the parent of `listener`, `job` or
/// `.control`), where the unit's limits and counters are.
pub fn unit_of(own: &Path) -> &Path {
    match own.file_name().and_then(|n| n.to_str()) {
        Some(LISTENER | JOB | ".control") => own.parent().unwrap_or(own),
        _ => own,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_in_a_subgroup_reads_its_units_limits() {
        let u = Path::new("/sys/fs/cgroup/runyard.slice/x.slice/runyard-runner@a.b.1.service");
        assert_eq!(unit_of(&u.join("job")), u);
        assert_eq!(unit_of(&u.join("listener")), u);
        assert_eq!(unit_of(&u.join(".control")), u);
        assert_eq!(unit_of(u), u);
    }
}
