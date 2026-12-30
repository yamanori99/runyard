//! runyard-scout: what runyard-master needs to know from GitHub, so that the master itself reads
//! no token and waits for no network. It asks GitHub for the queued jobs, the repositories made
//! public, the jobs the runners run (demand.rs, job_link.rs), and writes what it found with the
//! time under its own directory, /run/runyard-scout/out (demand.json, stuck, job.<unit>,
//! token-expiry/); runyard-master reads it and takes an answer that is too old as no answer:
//! seats by turns.
//!
//! It is the one role that talks to the internet with a token, so it holds nothing else: it runs
//! as a user of its own that systemd makes for it (DynamicUser), reads the tokens as credentials
//! systemd hands it, writes only its directory, and has no capabilities. What it needs from the
//! host it reads: the settings, the runner records, the units' states, and the name of each
//! running job and the run its job-started hook noted, which runyard-observe writes
//! (job_sizes::name_file, job_link::run_file), and which runners have a job, from runyard-observe's
//! look (look.rs). What jobs may reach is
//! checked by root (runyard-probe, network.rs).

use crate::host::master::{self, demand, seats};
use crate::host::observe::look;
use crate::host::{Out, Paths};
use crate::seat_limit;
use crate::sys;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

/// What stays of runyard-scout's place while it is stopped or starts again: root's, and the
/// runners' units do not see it (InaccessiblePaths of runyard-runner@.service).
const PLACE: &str = "/run/runyard-scout";

/// runyard-scout's directory (RuntimeDirectory=runyard-scout/out): everything it writes. systemd
/// makes it anew at each start of runyard-scout, inside PLACE, which it leaves alone. A runner's
/// unit keeps a directory out of sight only as long as that very directory exists, so what is
/// hidden from jobs is PLACE.
pub fn dir() -> PathBuf {
    PathBuf::from(
        crate::host::test_env("RUNYARD_SCOUT_DIR").unwrap_or_else(|| format!("{PLACE}/out")),
    )
}

/// For seat-check (root, before each start of a runner): PLACE exists and is root's, so that the
/// runner's unit can keep it out of sight whether or not runyard-scout has run since boot. A
/// PLACE that is not root's is runyard-scout's own directory from an older release, which wrote
/// there directly: what it left goes (the new one writes in `out`).
pub fn settle_place() -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    // a test's host is not this machine
    if crate::host::testing() {
        return Ok(());
    }
    let place = std::path::Path::new(PLACE);
    let why = |e: std::io::Error| format!("{PLACE}: {e}");
    if fs::symlink_metadata(place).is_ok_and(|m| !m.is_dir() || m.uid() != 0) {
        if fs::symlink_metadata(place).is_ok_and(|m| m.is_dir()) {
            for e in fs::read_dir(place).map_err(why)?.flatten() {
                if e.file_name() != "out" {
                    let _ = fs::remove_file(e.path()).or_else(|_| fs::remove_dir_all(e.path()));
                }
            }
            std::os::unix::fs::chown(place, Some(0), Some(0)).map_err(why)?;
        } else {
            fs::remove_file(place).map_err(why)?;
        }
    }
    crate::host::mkdir_mode(place, 0o755).map_err(why)
}

/// What the loop remembers between looks.
#[derive(Default)]
pub struct Scout {
    next_look: f64,
    /// When GitHub was last asked (uptime).
    last_look: Option<f64>,
    demand: Option<demand::State>,
    /// The repositories of organizations' runner groups.
    groups: demand::GroupCache,
    /// The running jobs not yet confirmed on GitHub (job_link.rs): when to ask again, how often
    /// asked.
    unconfirmed: BTreeMap<String, (f64, u32)>,
    /// Queued jobs already named in the journal as waiting too long (their URLs).
    stuck_said: BTreeSet<String>,
    /// Queued jobs seen, to find those GitHub cancels as not acquired (not_acquired.rs).
    lost: master::not_acquired::Watch,
    /// GitHub's answers and its rate limit, remembered between the looks (demand::Memo).
    memo: std::sync::Arc<demand::Memo>,
}

/// A queued job that has waited this long while a runner of its repository is online here is
/// named in the journal (seconds).
const STUCK_SECS: u64 = 600;

/// Name in the journal, once each, the queued jobs that wait too long: with a runner of their
/// repository online and idle here (GitHub may have given the job to a runner that is gone: these
/// are also kept in stuck.rs's file, for status, doctor and the job hook), or with none online
/// (and why not).
fn stuck_jobs(t: &mut Scout, out: &mut dyn Out) {
    let Some(st) = t.demand.as_ref().filter(|s| s.fallback.is_none()) else {
        return;
    };
    let d = seats::dir();
    let states = seats::unit_states();
    let holders = seats::holders(&d, &states);
    let held_back = fs::read_to_string(d.join("held-back")).unwrap_or_default();
    // which runners run a job: runyard-observe's look (this process cannot see the runners'
    // processes, journals or files); without a fresh one no runner is called idle
    let busy = busy_units();
    let mut queued_now = BTreeSet::new();
    let mut stuck = vec![];
    for (group, need) in &st.groups {
        let repo = st
            .repos
            .get(group)
            .cloned()
            .unwrap_or_else(|| group.clone());
        let online: Vec<&String> = holders
            .iter()
            .map(|(u, _)| u)
            .filter(|u| seats::group(u) == *group)
            .collect();
        for j in &need.jobs {
            queued_now.insert(j.url.clone());
            if j.waited < STUCK_SECS {
                continue;
            }
            let idle: Vec<&&String> = online
                .iter()
                .filter(|u| busy.as_ref().is_some_and(|b| !b.contains(**u)))
                .collect();
            let m = j.waited / 60;
            if !idle.is_empty() {
                stuck.push(master::stuck::Stuck {
                    repo: repo.clone(),
                    url: j.url.clone(),
                    minutes: m,
                });
            }
            if t.stuck_said.contains(&j.url) {
                continue;
            }
            out.line(&match (idle.first(), online.is_empty()) {
                (Some(u), _) => format!(
                    "{repo}: job {} has waited {m} min while {u} is online and idle: GitHub may have given it to a runner that is gone; re-run it (status and doctor say so too)",
                    j.url
                ),
                (None, true) => format!(
                    "{repo}: job {} has waited {m} min with no runner of it online here: {}",
                    j.url,
                    held_back.split_once(' ').map(|x| x.1.trim()).filter(|w| !w.is_empty()).unwrap_or("its runners wait for a seat")
                ),
                (None, false) => format!(
                    "{repo}: job {} has waited {m} min; the runners of it here are busy",
                    j.url
                ),
            });
            t.stuck_said.insert(j.url.clone());
        }
    }
    t.stuck_said.retain(|u| queued_now.contains(u));
    master::stuck::write(&master::stuck::path(), &stuck);
}

/// Ask GitHub for the demand when it is time (every RUNYARD_DEMAND_POLL s, 15, and less often
/// while the rate limit runs low, demand::paced, or while every seat has a job, all_busy; after the rate limit is used up, when GitHub
/// counts again; after a pause GitHub asked for; after another error, after a minute). Not while an update or OS maintenance
/// runs.
fn refresh_demand(p: &Paths, t: &mut Scout, out: &mut dyn Out) {
    let now = crate::host::uptime();
    // also during an update: only a read, and status should not show a stale queue
    if now < t.next_look {
        return;
    }
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    // every seat has a job: asked less often, and at once when one ends
    if t.last_look.is_some_and(|l| now < l + demand::FULL_SECS)
        && all_busy(seat_limit::limit(&conf).ok(), busy_units().map(|b| b.len()))
    {
        return;
    }
    t.last_look = Some(now);
    let poll = crate::host::secs_or("RUNYARD_DEMAND_POLL", 15.0);
    let share = demand::Share::of(&conf);
    let served = demand::served(&p.records, &conf);
    let api = demand::Curl {
        dir: demand::token_source(),
        // a look at GitHub holds up the seats; it is cut at a minute (the watchdog)
        until: Some(std::time::Instant::now() + std::time::Duration::from_secs(50)),
        memo: Some(t.memo.clone()),
    };
    t.memo.start_look();
    let epoch = demand::now_epoch();
    let group_secs = crate::host::secs_or("RUNYARD_GROUP_POLL", demand::GROUP_SECS as f64) as i64;
    t.groups
        .0
        .retain(|_, (at, _, _)| epoch - *at < group_secs && epoch >= *at);
    let prev = t
        .demand
        .clone()
        .or_else(|| demand::load(&demand::state_path()));
    let mut st = demand::look(&api, &served, &mut t.groups, epoch, prev.as_ref());
    // repositories with queued jobs and no runner here: looked for less often, kept in between
    let unserved_every =
        crate::host::secs_or("RUNYARD_UNSERVED_POLL", demand::UNSERVED_SECS as f64) as i64;
    let limited = st.rate_limited();
    st.limited_at = demand::limited_times(prev.as_ref(), limited, epoch);
    // GitHub is not to be asked now: what is looked for less often stays as it was
    let held = limited || t.memo.paused(demand::now_epoch()).is_some();
    match prev {
        Some(p) if held || (epoch - p.unserved_at < unserved_every && epoch >= p.unserved_at) => {
            st.unserved = p.unserved;
            st.unserved_at = p.unserved_at;
            st.unserved_error = p.unserved_error;
        }
        _ => {
            let owners = demand::token_owners(&api.dir);
            let (u, err) = demand::look_unserved(
                &api,
                &owners,
                &demand::served_repos(&served, &t.groups),
                &demand::base_labels(&conf),
                epoch,
            );
            let before: Vec<&String> = t
                .demand
                .as_ref()
                .map(|d| d.unserved.keys().collect())
                .unwrap_or_default();
            for r in u.keys().filter(|r| !before.contains(r)) {
                out.line(&format!(
                    "jobs of {r} wait for runners like these, but it has none here: run `runyard sync` on your machine"
                ));
            }
            st.unserved = u;
            st.unserved_at = epoch;
            st.unserved_error = err;
        }
    }
    // repositories made public after their runners were registered: no seat for them
    let prev_public = t.demand.as_ref().map(|d| (d.public.clone(), d.public_at));
    match prev_public {
        Some((p, at)) if held || (epoch - at < demand::public_secs() && epoch >= at) => {
            st.public = p;
            st.public_at = at;
        }
        before => {
            let before = before.map(|b| b.0).unwrap_or_default();
            st.public = demand::look_public(&api, &served, &before);
            st.public_at = epoch;
            for r in st
                .public
                .values()
                .filter(|r| !before.values().any(|b| b == *r))
            {
                out.line(&format!(
                    "{r} is public: its runners get no seat. Run `runyard sync` on your machine to remove them"
                ));
            }
        }
    }
    st.rate = t.memo.rate();
    t.next_look = now
        + match st.fallback.as_deref() {
            // slower while the rate limit runs low (the answers of this look that counted)
            None => demand::next_in(
                share,
                demand::paced(
                    demand::interval(poll, demand::repos_asked(&served, &t.groups)),
                    t.memo.counted(),
                    st.rate,
                    share,
                    epoch,
                ),
                epoch as f64,
            ),
            Some(_) if limited => demand::after_limit(st.rate, epoch),
            Some(_) => poll.max(60.0),
        };
    // not before the pause GitHub asked for is over
    st.paused_until = t.memo.paused(demand::now_epoch());
    if let Some(until) = st.paused_until {
        t.next_look = t.next_look.max(now + (until - epoch) as f64);
        if t.demand.as_ref().and_then(|d| d.paused_until) != st.paused_until {
            out.line(&format!(
                "{}; GitHub is asked again in {:.0} s, and the last answers count until they are {} s old",
                demand::ApiError::Pause,
                t.next_look - now,
                demand::FRESH_SECS
            ));
        }
    }
    let before = t.demand.as_ref().and_then(|d| d.fallback.clone());
    if before != st.fallback {
        match &st.fallback {
            Some(f) if limited => out.line(&format!(
                "seats go by turns (an idle runner gives its seat up after {} s): {f}; GitHub is asked again in {:.0} s",
                demand::LIMITED_DWELL,
                t.next_look - now
            )),
            Some(f) => out.line(&format!(
                "seats go by turns (an idle runner gives its seat up after 30 s): {f}"
            )),
            None => out.line("seats go to the repositories whose jobs are queued (asked GitHub)"),
        }
    }
    // a repository whose queue GitHub does not tell, once, and when it is known again
    if st.fallback.is_none() {
        let was = t.demand.as_ref().map(|d| d.unknown.clone());
        let was = was.unwrap_or_default();
        let name = |g: &String| st.repos.get(g).cloned().unwrap_or_else(|| g.clone());
        for (g, u) in st.unknown.iter().filter(|(g, _)| !was.contains_key(*g)) {
            out.line(&format!(
                "{}: queued jobs unknown, so its runners get seats by turns: {}",
                name(g),
                u.why
            ));
        }
        for g in was.keys().filter(|g| st.groups.contains_key(*g)) {
            out.line(&format!("{}: queued jobs known again", name(g)));
        }
    }
    demand::save(&demand::state_path(), &st);
    t.demand = Some(st);
    stuck_jobs(t, out);
    not_acquired(t, &api, epoch, out);
}

/// The queued jobs that left the queue are looked up: one GitHub cancelled as not acquired is
/// named in the journal and kept for status and doctor (not_acquired.rs). Only where the queue is
/// known: elsewhere a job missing from it says nothing.
fn not_acquired(t: &mut Scout, api: &dyn demand::Api, now: i64, out: &mut dyn Out) {
    let Some(st) = t.demand.as_ref().filter(|s| s.fallback.is_none()) else {
        return;
    };
    let queued: Vec<(String, String)> = st
        .groups
        .iter()
        .flat_map(|(g, n)| {
            let repo = st.repos.get(g).cloned().unwrap_or_else(|| g.clone());
            n.jobs.iter().map(move |j| (repo.clone(), j.url.clone()))
        })
        .collect();
    let unknown: BTreeSet<&str> = st
        .unknown
        .keys()
        .map(|g| st.repos.get(g).unwrap_or(g).as_str())
        .collect();
    t.lost.saw(&queued, &|repo| unknown.contains(repo), now);
    // GitHub asked for a pause: no try is spent on it
    if t.memo.paused(demand::now_epoch()).is_some() {
        return;
    }
    let lost = t.lost.look(api, now);
    for l in &lost {
        out.line(&format!(
            "{}: GitHub cancelled job \"{}\" ({}) as not acquired by a runner: no runner took it although it was offered; re-run it",
            l.repo, l.name, l.url
        ));
    }
    master::not_acquired::add(&master::not_acquired::path(), &lost, now);
}

/// Find which GitHub job `u` runs (job_link.rs), for status and the journal: the run as soon as the
/// job-started hook noted it, the job once GitHub confirms it. Asked again every 30 s, at most 10
/// times; a job that stays unconfirmed is shown with its run's address.
fn identify(t: &mut Scout, u: &str, out: &mut dyn Out) {
    use crate::host::clerk::job_link::{self, Found};
    if !t.unconfirmed.contains_key(u) && job_link::load(u).is_some() {
        return;
    }
    let now = crate::host::uptime();
    // GitHub asked for a pause: no try is spent on it
    if t.memo.paused(demand::now_epoch()).is_some() {
        return;
    }
    let (next, tries) = t.unconfirmed.get(u).copied().unwrap_or((now, 0));
    if now < next || tries >= 10 {
        return;
    }
    let api = demand::Curl {
        dir: demand::token_source(),
        // one request (10 s at most), well within the watchdog
        until: Some(std::time::Instant::now() + std::time::Duration::from_secs(10)),
        memo: Some(t.memo.clone()),
    };
    let name = master::job_sizes::read_name(u);
    match job_link::resolve(u, &api, &crate::host::hostname(), name) {
        Found::Job(j) => {
            t.unconfirmed.remove(u);
            out.line(&format!(
                "{u}: runs \"{}\": {}",
                j.name.as_deref().unwrap_or("?"),
                j.url()
            ));
            job_link::save(u, &j);
        }
        Found::Run(j, why) => {
            if tries == 0 {
                out.line(&format!(
                    "{u}: runs a job of {}; which job is not confirmed yet ({why})",
                    j.run_url()
                ));
            }
            job_link::save(u, &j);
            t.unconfirmed.insert(u.to_string(), (now + 30.0, tries + 1));
        }
        // the hook may not have run yet: soon again
        Found::NoHint => {
            t.unconfirmed.insert(u.to_string(), (now + 5.0, tries + 1));
        }
    }
}

/// Every seat has a job. Not said without a limit on the seats (0) or while either is not known.
fn all_busy(limit: Option<u32>, busy: Option<usize>) -> bool {
    matches!((limit, busy), (Some(l), Some(b)) if l > 0 && b >= l as usize)
}

/// The runner units with a job, as runyard-observe's last look saw them; None without a fresh
/// look. runyard-scout runs as a user of its own with the runners' processes, journals and homes
/// hidden from it (runyard-scout.service), so it cannot tell by itself.
fn busy_units() -> Option<BTreeSet<String>> {
    let seen = look::load(&look::path())?.fresh(demand::now_epoch())?;
    Some(
        seen.units
            .iter()
            .filter(|(_, s)| s.busy)
            .map(|(u, _)| u.clone())
            .collect(),
    )
}

/// The runners with a job now: their job is looked up on GitHub. A unit whose job ended is
/// forgotten (runyard-observe forgets its job link).
fn jobs(t: &mut Scout, out: &mut dyn Out) {
    let busy: Vec<String> = busy_units().unwrap_or_default().into_iter().collect();
    t.unconfirmed.retain(|u, _| busy.contains(u));
    for u in &busy {
        identify(t, u, out);
    }
}

/// runyard-scout.service: look every 2 s; each stage asks only when it is due.
pub fn main(once: bool) -> i32 {
    crate::host::guard_signals();
    let p = Paths::get();
    let poll = crate::host::secs_or("RUNYARD_MASTER_POLL", 2.0);
    let mut out = crate::host::update::timers::Prefixed("runyard-scout: ");
    let mut t = Scout::default();
    demand::mark_started(&demand::started_path(), demand::now_epoch());
    let _ = crate::host::mkdir_mode(&dir(), 0o755);
    // Type=notify, WatchdogSec: each stage is bounded (GitHub 50 s)
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    loop {
        refresh_demand(&p, &mut t, &mut out);
        alive();
        jobs(&mut t, &mut out);
        alive();
        if once || !crate::host::nap(poll) {
            break;
        }
    }
    0
}

fn alive() {
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
}

#[cfg(test)]
mod tests {
    use super::all_busy;

    #[test]
    fn every_seat_has_a_job_only_when_that_is_known() {
        assert!(all_busy(Some(4), Some(4)));
        assert!(all_busy(Some(4), Some(5)));
        assert!(!all_busy(Some(4), Some(3)));
        // no limit on the seats, or no fresh look at the runners
        assert!(!all_busy(Some(0), Some(4)));
        assert!(!all_busy(None, Some(4)));
        assert!(!all_busy(Some(4), None));
    }
}
