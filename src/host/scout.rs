//! runyard-scout: what runyard-master needs to know from outside, so that the master itself reads
//! no token and waits for no network. It asks GitHub for the queued jobs, the repositories made
//! public, the jobs the runners run (demand.rs, job_link.rs), and tries what jobs may reach
//! (network.rs). It writes what it found under /run/runyard-seats with the time (demand.json,
//! network); runyard-master reads it and takes an answer that is too old as no answer: seats by
//! turns, runners offline while the network is not known.

use crate::host::master::{self, demand, network, seats};
use crate::host::{Out, Paths};
use crate::sys;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

/// What the loop remembers between looks.
#[derive(Default)]
pub struct Scout {
    next_look: f64,
    demand: Option<demand::State>,
    /// The repositories of organizations' runner groups.
    groups: demand::GroupCache,
    /// When to try the network access lists again (uptime).
    next_network: f64,
    /// The running jobs not yet confirmed on GitHub (job_link.rs): when to ask again, how often
    /// asked.
    unconfirmed: BTreeMap<String, (f64, u32)>,
    /// Queued jobs already named in the journal as waiting too long (their URLs).
    stuck_said: BTreeSet<String>,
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
                .filter(|u| !master::drain::busy_now(u))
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

/// Ask GitHub for the demand when it is time (every RUNYARD_DEMAND_POLL s, 15; after the
/// rate limit is used up, after 10 minutes; after another error, after a minute). Not while an
/// update or OS maintenance runs.
fn refresh_demand(p: &Paths, t: &mut Scout, out: &mut dyn Out) {
    let now = crate::host::uptime();
    // also during an update: only a read, and status should not show a stale queue
    if now < t.next_look {
        return;
    }
    let poll = crate::host::secs_or("RUNYARD_DEMAND_POLL", 15.0);
    let conf = sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let served = demand::served(&p.records, &conf);
    let api = demand::Curl {
        dir: demand::tokens_dir(),
        // a look at GitHub holds up the seats; it is cut at a minute (the watchdog)
        until: Some(std::time::Instant::now() + std::time::Duration::from_secs(50)),
    };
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
    let limited = st
        .fallback
        .as_deref()
        .is_some_and(|f| f.contains("rate limit"));
    match prev {
        Some(p)
            if limited || (epoch - p.unserved_at < unserved_every && epoch >= p.unserved_at) =>
        {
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
        Some((p, at)) if limited || (epoch - at < demand::PUBLIC_SECS && epoch >= at) => {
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
    t.next_look = now
        + match st.fallback.as_deref() {
            None => demand::interval(poll, demand::repos_asked(&served, &t.groups)),
            Some(f) if f.contains("rate limit") => 600.0,
            Some(_) => poll.max(60.0),
        };
    let before = t.demand.as_ref().and_then(|d| d.fallback.clone());
    if before != st.fallback {
        match &st.fallback {
            Some(f) => out.line(&format!(
                "seats go by turns (an idle runner gives its seat up after 30 s): {f}"
            )),
            None => out.line("seats go to the repositories whose jobs are queued (asked GitHub)"),
        }
    }
    demand::save(&demand::state_path(), &st);
    t.demand = Some(st);
    stuck_jobs(t, out);
}

/// Try what jobs may reach after boot and every 10 minutes (subnets change with DHCP and Wi-Fi);
/// runners go online only after a check passed. Not while an update or OS maintenance runs.
fn network(p: &Paths, t: &mut Scout, out: &mut dyn Out) {
    let now = crate::host::uptime();
    let before = network::state();
    if before == network::State::Ok && t.next_network == 0.0 {
        // a check since boot passed (the state is under /run): the next one in its time. One that
        // failed, perhaps by an older release before an update restarted this, is tried again now
        t.next_network = now + crate::host::secs_or("RUNYARD_NETWORK_POLL", 600.0);
        return;
    }
    if (before != network::State::Unknown && now < t.next_network) || master::maintenance(p) {
        return;
    }
    let after = network::check(p, out);
    if before != after {
        match &after {
            network::State::Ok => {
                out.line("network: jobs reach the internet, not the LAN (checked)")
            }
            network::State::Fail(e) => out.line(&format!("network: {e}")),
            network::State::Unknown => {}
        }
    }
    // after a failure sooner: a network that comes up late (Wi-Fi) should not keep CI off long
    let wait = match after {
        network::State::Ok => crate::host::secs_or("RUNYARD_NETWORK_POLL", 600.0),
        _ => 60.0,
    };
    t.next_network = now + wait;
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
    let (next, tries) = t.unconfirmed.get(u).copied().unwrap_or((now, 0));
    if now < next || tries >= 10 {
        return;
    }
    let api = demand::Curl {
        dir: demand::tokens_dir(),
        // one request (10 s at most), well within the watchdog
        until: Some(std::time::Instant::now() + std::time::Duration::from_secs(10)),
    };
    let name = master::job_sizes::running_job(u);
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

/// The runners with a job now: their job is looked up on GitHub. A unit whose job ended is
/// forgotten (runyard-master forgets its job link).
fn jobs(t: &mut Scout, out: &mut dyn Out) {
    let busy: Vec<String> = seats::unit_states()
        .into_iter()
        .filter(|(u, st)| st == "active" && master::drain::busy_now(u))
        .map(|(u, _)| u)
        .collect();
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
    // Type=notify, WatchdogSec: each stage is bounded (GitHub 50 s, the network check 1 min)
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    loop {
        network(&p, &mut t, &mut out);
        alive();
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
