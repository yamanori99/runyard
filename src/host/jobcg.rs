//! Inside a runner's unit, its job apart from its listener (0.18).
//!
//! The runner unit delegates its cgroup (Delegate=yes) and systemd starts the listener in the
//! subgroup `listener` (DelegateSubgroup=listener). The allocator, as root, keeps a subgroup
//! `job` and moves into it, every look, whatever the listener started (Runner.Worker and all the
//! job's processes, also those that left their parents). So:
//!
//! - when the kernel kills for lack of memory in the unit, it kills the job, all of it
//!   (memory.oom.group of `job`), and the listener stays: the runner keeps its session with
//!   GitHub and reports the job as failed (OOMPolicy=continue: systemd does not stop the unit);
//! - the listener's memory is protected from reclaim while a job uses the rest of the share
//!   (memory.low of `listener`);
//! - M4 stops a job by killing `job` (cgroup.kill), every process of it at once.
//!
//! The job cannot change any of this: the unit's cgroup files are read-only inside it
//! (ProtectControlGroups=yes), and `job` belongs to root. A process the job starts before the
//! allocator's next look (within 2 s) is in `listener` until then, still under the unit's
//! limits.

use super::share::{to_stop, unit_cgroup};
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

/// End the job of a split unit, all of its processes at once (cgroup.kill); None for a unit not
/// split.
pub fn kill_job(unit: &str) -> Option<usize> {
    let d = unit_cgroup(unit)?;
    if !d.join(LISTENER).is_dir() {
        return None;
    }
    place(unit);
    let job = d.join(JOB);
    let n = procs_in(&job).len();
    fs::write(job.join("cgroup.kill"), "1").ok()?;
    Some(n)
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
