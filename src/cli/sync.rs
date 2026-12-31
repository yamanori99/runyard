//! `sync`: make the hosts match a declaration file (runyard.toml) that is kept apart from this
//! tool, normally in a private repository of its own cloned to ~/.config/runyard.
//!
//! It shows the plan and, on a terminal, asks once (y/N; --yes does not ask), then changes each host in
//! one ssh session, with each host's sudo password asked for before any of them:
//!   1. host settings that differ from the file (`config set`; [defaults] config applies to every
//!      host, a host's own config wins). Lowering max-concurrent-jobs cuts no job: idle runners
//!      go offline first, a runner with a job keeps it until the job ends (host/master.rs),
//!   2. runners the file does not declare are removed, but only while idle (`remove --idle-only`:
//!      a runner in the middle of a job is kept and removed by a later sync),
//!   3. repositories whose runners differ from the host's seats (`add`, which also
//!      removes idle runners above the count).
//!
//! Then it reads the hosts again and shows what is left, and sets or deletes the repository
//! variable CI_RUNS_ON. Hosts that are not in the file are never touched. Registrations to an
//! organization the file does not serve as a whole are left alone; for one it does, sync also keeps
//! the organization's runner group `runyard` (orggroup.rs).

use crate::builds::Build;
use crate::cli::admin::RUNS_ON;
use crate::cli::remote::{self, TokenFile, sh_quote};
use crate::config::{self, Key};
use crate::host::master::demand;
use crate::registration_token::Kind;
use crate::report::{Event, Report, Same, Setting, count};
use crate::run::{Captured, Connection, Interactive};
use crate::sys::Conf;
use crate::target::{self, Target};

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The oldest host program sync manages: the oldest a new version takes over
/// (`host check-upgrade`). An older host is installed again (`runyard init --host`).
pub const MIN_HOST_VERSION: (u64, u64, u64) = crate::host::update::upgrade::OLDEST_FROM;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileDecl {
    /// settings for every host; a host's own [hosts.<name>] config wins
    #[serde(default)]
    defaults: HostDecl,
    #[serde(default)]
    hosts: BTreeMap<String, HostDecl>,
    /// removed in 0.22 ([[repo]]): read only to say what to write instead
    #[serde(default)]
    repo: Vec<toml::Value>,
    /// settings of one repository ("owner/repo"); which hosts serve it is said by serve
    #[serde(default)]
    repos: BTreeMap<String, RepoDecl>,
    /// repositories never served, even when an owner's look finds them
    #[serde(default)]
    exclude: Vec<String>,
    /// how long `status --all` waits for a host, in seconds
    #[serde(default, rename = "status-timeout")]
    status_timeout: Option<u64>,
}

/// How long `status --all` waits for a host's answer when the declaration does not say.
const STATUS_TIMEOUT_SECS: u64 = 20;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct HostDecl {
    #[serde(default)]
    config: BTreeMap<String, toml::Value>,
    /// "owner/repo", or "owner" for the owner's private repositories that want these runners;
    /// [defaults] serve is for the hosts without their own
    serve: Option<Vec<String>>,
    /// which builds of runyard the host runs: "release" (the default) or "dev"
    channel: Option<String>,
    /// one build of runyard the host keeps ("0.20.0", or "dev@<commit>"), older ones too
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RepoDecl {
    labels: Option<String>,
    runs_on: Option<bool>,
}

/// The declaration, checked.
pub struct Fleet {
    pub hosts: Vec<HostSpec>,
    /// What serve gives, once expanded (`Fleet::expand`).
    pub repos: Vec<RepoSpec>,
    /// [repos."owner/repo"] of the declaration, by lowercase owner/repo.
    pub settings: BTreeMap<String, RepoSettings>,
    /// owner/repo never served (lowercase).
    pub exclude: BTreeSet<String>,
    /// How long `status --all` waits for a host's answer.
    pub status_timeout: std::time::Duration,
    /// What was accepted but deserves a change in the file.
    pub warnings: Vec<String>,
    /// Whether each repository's README carries the keep-private badge (owner/repo, lower
    /// case), as sync found; a repository it could not read is missing.
    pub badges: BTreeMap<String, bool>,
}

/// The settings a declaration gives one repository.
pub struct RepoSettings {
    pub full: String,
    pub labels: Option<String>,
    pub runs_on: bool,
}

pub struct HostSpec {
    pub name: String,
    pub config: Vec<(&'static Key, String)>,
    /// Where each declared setting comes from: [defaults.config] or [hosts.<name>.config].
    pub from: BTreeMap<&'static str, String>,
    pub serve: Vec<Serve>,
    /// The build of runyard it is to run.
    pub want: Want,
}

/// The build of runyard a host is to run, as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    /// The latest release (channel = "release", the default).
    Release,
    /// The newest development build (channel = "dev").
    Dev,
    /// This build, older or newer than what it runs (version = "..."); it does not follow.
    Pin(Build),
}

/// Read `version = "..."` of a host: 0.20.0 (v0.20.0 too), or dev@<commit> with its first 12
/// hexadecimal digits or more, as `runyard update --dev <commit>` names it. A short commit is
/// made whole when the plan is made, from the build's pre-release.
fn pin_of(v: &str) -> Option<Build> {
    let t = v.trim();
    if let Some(c) = t.strip_prefix("dev@") {
        let c = c.to_ascii_lowercase();
        return ((12..=40).contains(&c.len()) && c.chars().all(|x| x.is_ascii_hexdigit()))
            .then_some(Build::Dev(c));
    }
    crate::builds::tag_of(t).map(Build::Release)
}

/// The build a host is to run, as found on this machine before the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub build: Build,
    /// Its version, for a release (a development build is known by its commit).
    pub version: Option<semver::Version>,
    /// Declared with version = "...": it may be older than what runs.
    pub pinned: bool,
    /// The version of a development build, from the title GitHub gives it.
    pub title: Option<String>,
    /// The default branch's commit this development build stands in for, and why: "8314bd0
    /// (its build ended: failure)".
    pub instead: Option<String>,
}

impl Wanted {
    pub fn release(tag: &str, pinned: bool) -> Option<Wanted> {
        Some(Wanted {
            build: Build::Release(tag.to_string()),
            version: Some(semver::Version::parse(tag.trim_start_matches('v')).ok()?),
            pinned,
            title: None,
            instead: None,
        })
    }
}

/// What a host on `version` (its --version) is to do to run `w`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Stay,
    Up,
    /// Older than what runs: only when pinned.
    Down,
    /// Older than what runs and not pinned: left as it is.
    Newer,
}

pub fn move_to(version: &str, w: &Wanted) -> Move {
    let running = version
        .split_whitespace()
        .find_map(|x| semver::Version::parse(x).ok());
    match (&w.build, &w.version, running) {
        (Build::Dev(c), _, _) if crate::builds::is_dev_of(version, c) => Move::Stay,
        (Build::Dev(_), _, _) => Move::Up,
        (_, Some(want), Some(run)) if &run == want => Move::Stay,
        (_, Some(want), Some(run)) if &run > want && w.pinned => Move::Down,
        (_, Some(want), Some(run)) if &run > want => Move::Newer,
        _ => Move::Up,
    }
}

/// What a host serves, as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Serve {
    /// owner/repo
    Repo(String),
    /// an owner whose private repositories are looked through (discover.rs)
    Owner(String),
}

pub struct RepoSpec {
    pub target: Target,
    pub full: String,
    pub hosts: Vec<String>,
    pub base: String,
    pub labels: Option<String>,
    pub runs_on: bool,
    /// For an organization served as a whole: the repositories its runner group selects.
    pub group: Vec<crate::cli::discover::Found>,
}

fn valid_host(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

fn value_text(k: &Key, v: &toml::Value) -> Result<String, String> {
    let s = match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Boolean(b) => if *b { "on" } else { "off" }.to_string(),
        _ => return Err(format!("{}: give a string, a number or true/false", k.name)),
    };
    config::check(k, &s)
}

/// The numbers of the lines (from 1) that set `key` (`key = ...`), for a message that says which
/// line to change.
fn lines_setting(text: &str, key: &str) -> Vec<usize> {
    // `key = ` at the start of a line, or in an inline table (`config = { key = 1 }`)
    let sets = |l: &str| {
        l.match_indices(key).any(|(i, _)| {
            let before = l.get(..i).and_then(|b| b.trim_end().chars().last());
            let after = l.get(i + key.len()..).unwrap_or("").trim_start();
            matches!(before, None | Some('{' | ',')) && after.starts_with('=')
        })
    };
    text.lines()
        .enumerate()
        .filter(|(_, l)| sets(l))
        .map(|(i, _)| i + 1)
        .collect()
}

fn at_lines(v: &[usize]) -> String {
    match v {
        [] => "the file".into(),
        [one] => format!("line {one}"),
        _ => format!(
            "lines {}",
            v.iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// What to write in place of [[repo]] (removed in 0.22): the repositories in serve, and what a
/// table set besides its name in [repos."owner/repo"].
fn repo_tables_removed(text: &str, tables: &[toml::Value]) -> String {
    let lines: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| l.trim() == "[[repo]]")
        .map(|(i, _)| i + 1)
        .collect();
    let mut everywhere: Vec<String> = vec![];
    let mut on_hosts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut settings: Vec<String> = vec![];
    for t in tables {
        let name = t
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("owner/repo");
        let quoted = format!("\"{name}\"");
        match t.get("hosts").and_then(|v| v.as_array()) {
            Some(hs) => {
                for h in hs.iter().filter_map(|h| h.as_str()) {
                    on_hosts
                        .entry(h.to_string())
                        .or_default()
                        .push(quoted.clone());
                }
            }
            None => everywhere.push(quoted.clone()),
        }
        let mut set: Vec<String> = vec![];
        if let Some(l) = t.get("labels").and_then(|v| v.as_str()) {
            set.push(format!("labels = \"{l}\""));
        }
        if let Some(r) = t.get("runs-on").and_then(|v| v.as_bool()) {
            set.push(format!("runs-on = {r}"));
        }
        if !set.is_empty() {
            settings.push(format!("[repos.{quoted}] {}", set.join(", ")));
        }
    }
    let mut write: Vec<String> = vec![];
    if !everywhere.is_empty() {
        write.push(format!("[defaults] serve = [{}]", everywhere.join(", ")));
    }
    for (h, rs) in &on_hosts {
        write.push(format!("[hosts.{h}] serve = [{}]", rs.join(", ")));
    }
    write.extend(settings);
    if !everywhere.is_empty() {
        write.push(
            "(a host with a serve of its own does not take [defaults] serve: add them there too)"
                .into(),
        );
    }
    format!(
        "{}: [[repo]] was removed in 0.22: a host's serve names its repositories. In place of these tables, write:\n{}",
        at_lines(&lines),
        write
            .iter()
            .map(|w| format!("  {w}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// The setting that `parse` works out from the number of hosts.
const GITHUB_SHARE: &str = "github-share";

/// Read and check a declaration. A setting that runyard no longer has stops it, with the lines
/// to delete: one that is quietly ignored would leave the file saying what does not happen.
pub fn parse(text: &str) -> Result<Fleet, String> {
    let f: FileDecl = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut warnings: Vec<String> = vec![];
    let mut removed: Vec<String> = vec![];
    if !f.repo.is_empty() {
        removed.push(repo_tables_removed(text, &f.repo));
    }
    for c in std::iter::once(&f.defaults.config).chain(f.hosts.values().map(|h| &h.config)) {
        for k in c.keys() {
            if ["follow", "RUNYARD_FOLLOW", "channel", "RUNYARD_CHANNEL"].contains(&k.as_str()) {
                let m = format!(
                    "{}: write `channel = \"release\"` or `\"dev\"` (or `version = \"X.Y.Z\"` to keep one build) in [hosts.<name>] or [defaults], in place of config {k}",
                    at_lines(&lines_setting(text, k))
                );
                if !removed.contains(&m) {
                    removed.push(m);
                }
                continue;
            }
            if let Some((n, _, why)) = config::retired(k) {
                let m = format!(
                    "{}: `{n}` is {why}; delete it",
                    at_lines(&lines_setting(text, k))
                );
                if !removed.contains(&m) {
                    removed.push(m);
                }
            }
        }
    }
    if !removed.is_empty() {
        return Err(removed.join("\n"));
    }
    if f.hosts.is_empty() {
        return Err("no [hosts.<name>] table: the file must name the hosts it manages".into());
    }
    let mut hosts = vec![];
    for (place, (name, h)) in f.hosts.iter().enumerate() {
        if !valid_host(name) {
            return Err(format!(
                "invalid host name '{name}' (letters, digits, '-', '_', '.')"
            ));
        }
        let mut cfg: Vec<(&'static Key, String)> = vec![];
        let mut from: BTreeMap<&'static str, String> = BTreeMap::new();
        for (table, c) in [("defaults", &f.defaults.config), (name.as_str(), &h.config)] {
            let at = if table == "defaults" {
                "[defaults.config]".to_string()
            } else {
                format!("[hosts.{name}.config]")
            };
            for (k, v) in c {
                let key = config::key(k).map_err(|e| format!("{at}: {e}"))?;
                let val = value_text(key, v).map_err(|e| format!("{at}: {e}"))?;
                cfg.retain(|(x, _)| x.name != key.name);
                cfg.push((key, val));
                from.insert(key.name, at.clone());
            }
        }
        let mut serve: Vec<Serve> = vec![];
        let at = format!("[hosts.{name}] serve");
        for item in h
            .serve
            .as_ref()
            .or(f.defaults.serve.as_ref())
            .into_iter()
            .flatten()
        {
            let sv = if item.contains('/') {
                match Target::parse(item, false) {
                    Ok(Target::Repo { owner, repo }) => Serve::Repo(format!("{owner}/{repo}")),
                    _ => return Err(format!("{at}: '{item}' is not <owner>/<repo>")),
                }
            } else if crate::host::master::demand::valid_owner(item) {
                Serve::Owner(item.clone())
            } else {
                return Err(format!(
                    "{at}: '{item}' is neither <owner>/<repo> nor a GitHub owner"
                ));
            };
            let key = |x: &Serve| match x {
                Serve::Repo(r) | Serve::Owner(r) => r.to_ascii_lowercase(),
            };
            if serve.iter().any(|x| key(x) == key(&sv)) {
                return Err(format!("{at}: '{item}' is listed twice"));
            }
            serve.push(sv);
        }
        // The build of runyard: a pin keeps the host on it (it does not follow), a channel names
        // what it follows; the host's own follow setting is written from these.
        let (want, at) = match (
            &h.version,
            &h.channel,
            &f.defaults.version,
            &f.defaults.channel,
        ) {
            (Some(v), _, _, _) => (Some((v, true)), format!("[hosts.{name}] version")),
            (None, Some(c), _, _) => (Some((c, false)), format!("[hosts.{name}] channel")),
            (None, None, Some(v), _) => (Some((v, true)), "[defaults] version".to_string()),
            (None, None, None, Some(c)) => (Some((c, false)), "[defaults] channel".to_string()),
            _ => (None, String::new()),
        };
        let want = match want {
            None => Want::Release,
            Some((v, true)) => {
                let b = pin_of(v).ok_or_else(|| {
                    format!(
                        "{at}: '{v}' names no build (X.Y.Z, or dev@<commit> with its first 12 digits or more)"
                    )
                })?;
                if let Build::Release(t) = &b
                    && v.trim().starts_with('v')
                {
                    warnings.push(format!(
                        "{at}: write \"{}\" (runyard names a release without its v)",
                        t.trim_start_matches('v')
                    ));
                }
                Want::Pin(b)
            }
            Some((c, false)) => match c.as_str() {
                "release" => Want::Release,
                "dev" => Want::Dev,
                _ => return Err(format!("{at}: '{c}' is neither \"release\" nor \"dev\"")),
            },
        };
        if !at.is_empty() {
            let key = config::key("channel").map_err(|e| format!("internal: {e}"))?;
            let v = match &want {
                Want::Release => "release",
                Want::Dev => "dev",
                Want::Pin(_) => "off",
            };
            cfg.retain(|(x, _)| x.name != key.name);
            cfg.push((key, v.to_string()));
            from.insert(key.name, at);
        }
        // GitHub's request limit is one for all the hosts: each is told its place among them
        if !from.contains_key(GITHUB_SHARE)
            && (2..=demand::MOST_HOSTS as usize).contains(&f.hosts.len())
        {
            let key = config::key(GITHUB_SHARE).map_err(|e| format!("internal: {e}"))?;
            cfg.push((key, format!("{}/{}", place + 1, f.hosts.len())));
            from.insert(key.name, "the number of hosts in the file".into());
        }
        hosts.push(HostSpec {
            name: name.clone(),
            config: cfg,
            from,
            serve,
            want,
        });
    }
    let mut settings: BTreeMap<String, RepoSettings> = BTreeMap::new();
    for (name, r) in &f.repos {
        let at = format!("[repos.\"{name}\"]");
        let full = match Target::parse(name, false) {
            Ok(Target::Repo { owner, repo }) => format!("{owner}/{repo}"),
            _ => return Err(format!("{at}: give <owner>/<repo>")),
        };
        if let Some(l) = &r.labels
            && (l.is_empty()
                || !l
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.,-".contains(c)))
        {
            return Err(format!(
                "{at}: labels must be comma-separated labels of [A-Za-z0-9_.-]"
            ));
        }
        let key = full.to_ascii_lowercase();
        if settings.contains_key(&key) {
            return Err(format!("{at}: {full} is declared twice"));
        }
        settings.insert(
            key,
            RepoSettings {
                full,
                labels: r.labels.clone(),
                runs_on: r.runs_on.unwrap_or(true),
            },
        );
    }
    let mut exclude = BTreeSet::new();
    for e in &f.exclude {
        match Target::parse(e, false) {
            Ok(Target::Repo { owner, repo }) => {
                exclude.insert(format!("{owner}/{repo}").to_ascii_lowercase());
            }
            _ => return Err(format!("exclude: '{e}' is not <owner>/<repo>")),
        }
    }
    let named: Vec<&String> = settings
        .values()
        .map(|r| &r.full)
        .chain(hosts.iter().flat_map(|h| {
            h.serve.iter().filter_map(|s| match s {
                Serve::Repo(r) => Some(r),
                Serve::Owner(_) => None,
            })
        }))
        .collect();
    if let Some(r) = named
        .iter()
        .find(|r| exclude.contains(&r.to_ascii_lowercase()))
    {
        return Err(format!("{r} is both declared and excluded"));
    }
    let status_timeout = f.status_timeout.unwrap_or(STATUS_TIMEOUT_SECS);
    if !(1..=600).contains(&status_timeout) {
        return Err(format!(
            "status-timeout must be 1 to 600 (seconds), not {status_timeout}"
        ));
    }
    Ok(Fleet {
        status_timeout: std::time::Duration::from_secs(status_timeout),
        hosts,
        repos: vec![],
        settings,
        exclude,
        warnings,
        badges: BTreeMap::new(),
    })
}

impl Fleet {
    /// Every repository (owner/repo) with runners by the declaration, an organization's
    /// selected ones included.
    pub fn served_repos(&self) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for r in &self.repos {
            if r.full.contains('/') {
                out.push(r.full.clone());
            } else {
                out.extend(r.group.iter().map(|f| f.full.clone()));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The owners some host serves as a whole, lowercase.
    pub fn owners(&self) -> BTreeSet<String> {
        self.hosts
            .iter()
            .flat_map(|h| h.serve.iter())
            .filter_map(|s| match s {
                Serve::Owner(o) => Some(o.to_ascii_lowercase()),
                Serve::Repo(_) => None,
            })
            .collect()
    }

    /// Turn serve into repositories per host, with what the owners' looks found (lowercase owner
    /// -> repositories), with the settings [repos."owner/repo"] gives them.
    pub fn expand(
        &mut self,
        found: &BTreeMap<String, Vec<crate::cli::discover::Found>>,
        orgs: &BTreeSet<String>,
    ) -> Result<(), String> {
        // organizations served as a whole: one registration per organization, its runner group
        // selects the repositories
        let mut org_specs: BTreeMap<String, RepoSpec> = BTreeMap::new();
        for h in &self.hosts {
            for s in &h.serve {
                let Serve::Owner(o) = s else { continue };
                let key = o.to_ascii_lowercase();
                if !orgs.contains(&key) {
                    continue;
                }
                let group: Vec<crate::cli::discover::Found> = found
                    .get(&key)
                    .into_iter()
                    .flatten()
                    .filter(|f| !self.exclude.contains(&f.full.to_ascii_lowercase()))
                    .cloned()
                    .collect();
                let e = org_specs.entry(key).or_insert_with(|| {
                    let target = Target::Org { org: o.clone() };
                    RepoSpec {
                        base: target::key_base(&target),
                        target,
                        full: o.clone(),
                        hosts: vec![],
                        labels: None,
                        runs_on: true,
                        group,
                    }
                });
                e.hosts.push(h.name.clone());
            }
        }
        for spec in org_specs.values() {
            for r in self.settings.values() {
                let owner = r.full.split('/').next().unwrap_or("");
                if owner.eq_ignore_ascii_case(&spec.full) {
                    return Err(format!(
                        "[repos.\"{}\"]: the organization {} is served as a whole, its runners are the organization's; give the settings no repository of it",
                        r.full, spec.full
                    ));
                }
            }
        }
        // owner/repo (lowercase) -> (owner/repo, hosts)
        let mut serving: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
        for h in &self.hosts {
            for s in &h.serve {
                let list: Vec<String> = match s {
                    Serve::Repo(r) => vec![r.clone()],
                    Serve::Owner(o) if orgs.contains(&o.to_ascii_lowercase()) => vec![],
                    Serve::Owner(o) => found
                        .get(&o.to_ascii_lowercase())
                        .into_iter()
                        .flatten()
                        .filter(|f| !self.exclude.contains(&f.full.to_ascii_lowercase()))
                        .map(|f| f.full.clone())
                        .collect(),
                };
                for full in list {
                    let e = serving
                        .entry(full.to_ascii_lowercase())
                        .or_insert_with(|| (full.clone(), vec![]));
                    if !e.1.contains(&h.name) {
                        e.1.push(h.name.clone());
                    }
                }
            }
        }
        for (key, (full, hosts)) in serving {
            let Ok(target) = Target::parse(&full, false) else {
                continue;
            };
            let base = target::key_base(&target);
            let set = self.settings.get(&key);
            self.repos.push(RepoSpec {
                target,
                full,
                hosts,
                base,
                labels: set.and_then(|x| x.labels.clone()),
                runs_on: set.is_none_or(|x| x.runs_on),
                group: vec![],
            });
        }
        for (key, r) in &self.settings {
            if !self.repos.iter().any(|x| x.full.eq_ignore_ascii_case(key)) {
                self.warnings.push(format!(
                    "[repos.\"{}\"]: no host serves it, so its settings do nothing",
                    r.full
                ));
            }
        }
        self.repos.extend(org_specs.into_values());
        Ok(())
    }
}

/// A runner the host recorded when it was added (/etc/runyard/instances/<name>.json).
#[derive(Debug, Clone)]
pub struct Record {
    pub name: String,
    pub url: String,
    /// Its name on GitHub (`<machine>-<n>`); empty if the record does not say.
    pub runner_name: String,
    /// Registered with --disableupdate: systemd starts its listener, runyard keeps its version.
    pub direct: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HostState {
    /// The output of `--version` of the host's program, if it has one.
    pub version: Option<String>,
    pub records: Vec<Record>,
    pub conf: Conf,
    /// Registrations removed on the host that are still to be deleted on GitHub.
    pub pending: Vec<Pending>,
    /// What a sync that is running there is doing.
    pub sync_running: Option<String>,
    /// The last look for a new build of runyard ("time result detail", host/update/channel.rs).
    pub follow_last: Option<String>,
    /// Its program has `host install` (a build sent from here is installed by it).
    pub can_install: bool,
    /// Its sync writes events (JSON lines) that this machine lays out.
    pub events: bool,
    /// Its `host install --detach` can say it as events too.
    pub install_events: bool,
    /// Its `host sync-start` can install a build first (--install): it returns at once.
    pub sync_install: bool,
    /// Its `add` can register named runners again (--reregister-member).
    pub can_reregister: bool,
    /// It knows the setting github-share.
    pub knows_share: bool,
    /// Runners (by record name) whose registration GitHub no longer has: filled in by sync from
    /// GitHub, not by the host.
    pub gone: BTreeSet<String>,
    /// Every repository the host has served (owner/repo, lower case).
    pub served: BTreeSet<String>,
    /// The repositories whose jobs warn that their README lacks the keep-private badge; None:
    /// the host's runyard does not know this yet.
    pub unbadged: Option<BTreeSet<String>>,
    /// The first addresses past its router that its jobs reach (network.rs): perhaps the site's
    /// own network.
    pub beyond: Vec<std::net::IpAddr>,
    /// The machine's own name, as its runners are named on GitHub (`<name>-<n>`); None from a
    /// host that did not say it.
    pub machine: Option<String>,
    /// /etc/machine-id; None from a host that did not say it.
    pub machine_id: Option<String>,
    /// Its memory in bytes and its CPUs, for the settings that are worked out from them (auto);
    /// None from a host that did not say them.
    pub size: Option<(u64, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub instance: String,
    pub url: String,
    pub runner_name: String,
    /// GitHub's id of the registration; None in a record from before 0.23, which only names it.
    pub runner_id: Option<u64>,
}

impl HostState {
    /// The program to run on the host: the new name once installed, the old one before.
    pub fn program(&self) -> &'static str {
        match &self.version {
            Some(v) if v.starts_with("runyard ") => "runyard",
            _ => "runyard",
        }
    }
    /// The release the host's runyard is or leads to: "runyard 0.21.0-DEV (abc1234, dev build)"
    /// gives (0, 21, 0). A pre-release of a version already holds what the version's features
    /// need, so the steps that wait for a version compare these numbers.
    pub fn version_triple(&self) -> Option<(u64, u64, u64)> {
        let v = self.version.as_deref()?;
        v.split_whitespace().find_map(triple_of)
    }
    pub fn new_enough(&self) -> bool {
        self.version_triple().is_some_and(|v| v >= MIN_HOST_VERSION)
    }
}

/// Run on the host as the login user (no sudo): the records and the settings are readable by
/// everyone (the hooks read the settings as the runner users).
pub const STATE_SCRIPT: &str = r#"v=$(runyard --version 2>/dev/null || runyard --version 2>/dev/null || echo none)
echo "RUNYARD-VERSION $v"
for f in /etc/runyard/instances/*.json; do
  [ -f "$f" ] || continue
  n=${f##*/}
  echo "RUNYARD-RECORD ${n%.json}"
  tr -d '\n' < "$f"
  echo
done
for f in /var/lib/runyard/deregister/*.json; do
  [ -f "$f" ] || continue
  echo "RUNYARD-DEREG $(tr -d '\n' < "$f")"
done
if systemctl is-active -q runyard-sync.service 2>/dev/null; then
  echo "RUNYARD-SYNC $(head -c 300 /var/lib/runyard/sync/state 2>/dev/null | tr -d '\n')"
fi
echo "RUNYARD-FOLLOW $(head -c 2000 /var/lib/runyard/follow/last 2>/dev/null | tr -d '\n')"
if runyard host install --help >/dev/null 2>&1; then echo RUNYARD-INSTALL; fi
if runyard host sync-follow --help 2>/dev/null | grep -q -- --events; then echo RUNYARD-EVENTS; fi
if runyard host install --help 2>/dev/null | grep -q -- --events; then echo RUNYARD-INSTALL-EVENTS; fi
if runyard host sync-start --help 2>/dev/null | grep -q -- --install; then echo RUNYARD-SYNC-INSTALL; fi
if runyard add --help 2>/dev/null | grep -q -- --reregister-member; then echo RUNYARD-REREGISTER; fi
if runyard config get github-share >/dev/null 2>&1; then echo RUNYARD-GITHUB-SHARE; fi
echo "RUNYARD-SERVED $(tr '\n' ' ' < /var/lib/runyard/served 2>/dev/null)"
if u=$(runyard host unbadged 2>/dev/null); then echo "RUNYARD-UNBADGED $u"; fi
echo "RUNYARD-BEYOND $(head -c 200 /run/runyard-seats/beyond 2>/dev/null | tr -d '\n')"
echo "RUNYARD-MACHINE $(uname -n 2>/dev/null)"
echo "RUNYARD-MACHINE-ID $(head -c 64 /etc/machine-id 2>/dev/null | tr -d '\n')"
echo "RUNYARD-SIZE $(sed -n 's/^MemTotal: *\([0-9]*\) kB$/\1/p' /proc/meminfo 2>/dev/null) $(nproc 2>/dev/null)"
echo RUNYARD-CONF
cat /etc/runyard/runyard.conf 2>/dev/null
true"#;

pub fn parse_state(text: &str) -> HostState {
    let mut st = HostState::default();
    let mut lines = text.lines();
    let mut conf = String::new();
    while let Some(line) = lines.next() {
        let line = line.trim_end_matches('\r');
        if let Some(v) = line.strip_prefix("RUNYARD-VERSION ") {
            let v = v.trim();
            st.version = (v != "none" && !v.is_empty()).then(|| v.to_string());
        } else if let Some(name) = line.strip_prefix("RUNYARD-RECORD ") {
            let json = lines.next().unwrap_or("");
            let v = serde_json::from_str::<serde_json::Value>(json).unwrap_or_default();
            let url = v
                .get("url")
                .and_then(|u| u.as_str())
                .map(String::from)
                .unwrap_or_default();
            st.records.push(Record {
                name: name.trim().to_string(),
                url,
                runner_name: v
                    .get("runner_name")
                    .and_then(|u| u.as_str())
                    .unwrap_or_default()
                    .to_string(),
                direct: v.get("start").and_then(|x| x.as_str()) == Some("direct"),
            });
        } else if let Some(j) = line.strip_prefix("RUNYARD-DEREG ") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(j) {
                let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                st.pending.push(Pending {
                    instance: g("instance"),
                    url: g("url"),
                    runner_name: g("runner_name"),
                    runner_id: v.get("runner_id").and_then(|x| x.as_u64()),
                });
            }
        } else if let Some(t) = line.strip_prefix("RUNYARD-FOLLOW") {
            let t = t.trim();
            st.follow_last = (!t.is_empty()).then(|| t.to_string());
        } else if let Some(t) = line.strip_prefix("RUNYARD-SERVED") {
            st.served = t.split_whitespace().map(str::to_ascii_lowercase).collect();
        } else if let Some(t) = line.strip_prefix("RUNYARD-UNBADGED") {
            st.unbadged = Some(t.split_whitespace().map(str::to_ascii_lowercase).collect());
        } else if let Some(t) = line.strip_prefix("RUNYARD-BEYOND") {
            st.beyond = t
                .split_whitespace()
                .filter_map(|a| a.parse().ok())
                .collect();
        } else if let Some(t) = line.strip_prefix("RUNYARD-MACHINE-ID") {
            // systemd's id of the installation: the same on two machines only when one disk
            // was copied to the other
            let t = t.trim();
            st.machine_id = (t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| t.to_ascii_lowercase());
        } else if let Some(t) = line.strip_prefix("RUNYARD-MACHINE") {
            // the short name, as crate::host::hostname gives it on the host
            st.machine = t
                .trim()
                .split('.')
                .next()
                .filter(|n| !n.is_empty())
                .map(str::to_string);
        } else if let Some(t) = line.strip_prefix("RUNYARD-SIZE") {
            let mut w = t.split_whitespace();
            st.size = w
                .next()
                .and_then(|kib| kib.parse::<u64>().ok())
                .zip(w.next().and_then(|n| n.parse::<u32>().ok()))
                .map(|(kib, cpus)| (kib.saturating_mul(1024), cpus));
        } else if line == "RUNYARD-INSTALL" {
            st.can_install = true;
        } else if line == "RUNYARD-EVENTS" {
            st.events = true;
        } else if line == "RUNYARD-INSTALL-EVENTS" {
            st.install_events = true;
        } else if line == "RUNYARD-SYNC-INSTALL" {
            st.sync_install = true;
        } else if line == "RUNYARD-REREGISTER" {
            st.can_reregister = true;
        } else if line == "RUNYARD-GITHUB-SHARE" {
            st.knows_share = true;
        } else if let Some(t) = line.strip_prefix("RUNYARD-SYNC") {
            st.sync_running = Some(t.trim().to_string());
        } else if line == "RUNYARD-CONF" {
            for l in lines.by_ref() {
                conf.push_str(l);
                conf.push('\n');
            }
        }
    }
    st.conf = Conf::parse(&conf);
    // `host install --detach` of the development builds before 0.21.0-DEV.80 ran the system's
    // `host` in place of runyard: such a host is updated the way of before (bootstrap)
    if st.can_install && !detach_works(st.version.as_deref().unwrap_or("")) {
        st.can_install = false;
    }
    // a host from before a setting was renamed reports it under its old name; its update renames
    // it (migrate_conf), so the plan compares it under the new one
    for (_, old_var, _, var, _) in config::RENAMED {
        if let Some(v) = st.conf.values.remove(*old_var) {
            st.conf.values.entry(var.to_string()).or_insert(v);
        }
    }
    st
}

/// Hosts of the declaration whose machines say the same name (case ignored, as GitHub compares
/// runner names): one line each. Their runners would have the same names on GitHub, and the
/// registration of one (with --replace) would take the other's runners over.
fn same_machine_names<'a>(hosts: impl Iterator<Item = (&'a str, &'a HostState)>) -> Vec<String> {
    let mut by: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (h, st) in hosts {
        if let Some(m) = &st.machine {
            by.entry(m.to_ascii_lowercase()).or_default().push(h);
        }
    }
    by.into_iter()
        .filter(|(_, hs)| hs.len() > 1)
        .map(|(m, hs)| {
            format!(
                "{} have the same machine name '{m}': their runners would be named alike on GitHub and take each other's registrations",
                hs.join(" and ")
            )
        })
        .collect()
}

/// Hosts of the declaration with the same /etc/machine-id: one line each. Only a disk copied
/// from one machine to another gives two machines one id, and with it the same SSH host keys
/// and, after runyard was installed, the same runner registrations and read tokens.
fn same_machine_ids<'a>(hosts: impl Iterator<Item = (&'a str, &'a HostState)>) -> Vec<String> {
    let mut by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (h, st) in hosts {
        if let Some(m) = &st.machine_id {
            by.entry(m.as_str()).or_default().push(h);
        }
    }
    by.into_values()
        .filter(|hs| hs.len() > 1)
        .map(|hs| {
            format!(
                "{} have the same /etc/machine-id: one was copied from the other's disk, so they share what identifies a machine (SSH host keys, and runner registrations if runyard was installed before the copy)",
                hs.join(" and ")
            )
        })
        .collect()
}

/// The machine's own name when it is not the name the declaration reaches the host by (the part
/// after a user and `@`, up to the first dot, case ignored). An address says nothing.
fn other_machine_name<'a>(declared: &str, st: &'a HostState) -> Option<&'a str> {
    let m = st.machine.as_deref()?;
    let d = declared.rsplit('@').next().unwrap_or(declared);
    if d.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let d = d.split('.').next().unwrap_or(d);
    (!d.eq_ignore_ascii_case(m)).then_some(m)
}

/// The first development build of 0.21.0 whose `host install --detach` runs runyard.
const FIRST_GOOD_INSTALL_DEV: u64 = 80;

/// Does the host's `host install --detach` work? Not in 0.21.0-DEV.N for N below
/// [`FIRST_GOOD_INSTALL_DEV`]; every release has it right (0.21.0 is the first with it).
fn detach_works(says: &str) -> bool {
    let Some(v) = crate::host::update::upgrade::version_of(says) else {
        return false;
    };
    if (v.major, v.minor, v.patch) != (0, 21, 0) || v.pre.is_empty() {
        return true;
    }
    v.pre
        .as_str()
        .strip_prefix("DEV.")
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n >= FIRST_GOOD_INSTALL_DEV)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Config {
        key: &'static str,
        from: String,
        to: String,
    },
    Remove {
        instance: String,
        repo: Option<String>,
        why: String,
        /// The repository whose runners added in the same sync replace this one: it is removed
        /// only if they were added.
        after_add: Option<String>,
    },
    Add {
        repo: String,
        base: String,
        count: u32,
        have: Vec<u32>,
    },
    /// Runners to register again, each when idle, by `add` with the same count: registered
    /// before 0.18 (they update themselves; runyard is to keep their version), or with other
    /// labels than the host is to carry (`labels`: the new ones).
    Switch {
        repo: String,
        base: String,
        count: u32,
        members: Vec<u32>,
        labels: Option<String>,
    },
    /// Runners whose registration GitHub no longer has (deleted on GitHub, or by GitHub after
    /// 14 days offline): registered again by `add`, each while it is not running.
    Reregister {
        repo: String,
        base: String,
        count: u32,
        members: Vec<u32>,
    },
    /// The repositories whose jobs are to warn that their README lacks the keep-private badge.
    Badges {
        from: BTreeSet<String>,
        to: BTreeSet<String>,
    },
    /// The host runs another build of runyard than declared: install that one (last, after the
    /// other steps; done first, before the job).
    Update {
        from: String,
        to: Build,
        /// How a person reads `to` (0.22.0-DEV.10 (e574e50), 0.21.1).
        name: String,
        /// Older than what runs (declared with version = "...").
        down: bool,
    },
}

pub struct HostPlan {
    pub steps: Vec<Step>,
    /// Repositories already as declared: (repo, count, base).
    pub in_sync: Vec<(String, u32, String)>,
    /// Records left alone, with the reason.
    pub notes: Vec<String>,
}

/// The number of runners `add` gives a repository without --count. The declared value was
/// checked before planning (config::check, in `value_text`): one that does not read stops
/// sync there, so the Err here is a host's own file, which the host's doctor reports.
///
/// With max-concurrent-jobs auto the number follows the host's memory and CPUs (`size`, as the
/// host said them; a host that did not: 2).
fn default_count(conf: &Conf, size: Option<(u64, u32)>) -> u32 {
    let (total, cpus) = size.unwrap_or((0, 0));
    match crate::seat_limit::limit_of(conf, total, cpus) {
        Ok(0) | Err(_) => 2,
        Ok(n) => n.min(16),
    }
}

/// owner/repo of a registration's URL, or the organization's name.
fn repo_of_url(url: &str) -> Option<String> {
    match Target::from_url(url)? {
        Target::Repo { owner, repo } => Some(format!("{owner}/{repo}")),
        Target::Org { org } => Some(org),
    }
}

/// Parse a plan's repository: owner/repo, or an organization.
fn target_of(r: &str) -> Result<Target, String> {
    Target::parse(r, !r.contains('/'))
}

/// major.minor.patch of a SemVer version such as 0.20.0 or 0.21.0-DEV (pre-release and build
/// metadata dropped); None for anything else.
pub fn triple_of(w: &str) -> Option<(u64, u64, u64)> {
    semver::Version::parse(w)
        .ok()
        .map(|v| (v.major, v.minor, v.patch))
}

/// The newest release and development build, each asked for once, when a host wants it.
#[derive(Default)]
struct Newest {
    release: Option<Result<String, String>>,
    dev: Option<Result<(String, Option<String>), String>>,
    /// The default branch's commit the newest development build stands in for, and why.
    instead: Option<String>,
}

impl Newest {
    fn wanted(&mut self, w: &Want) -> Result<Wanted, String> {
        match w {
            Want::Pin(Build::Dev(c)) => Ok(Wanted {
                build: Build::Dev(if c.len() == 40 {
                    c.clone()
                } else {
                    crate::builds::dev_commit_of(c, crate::builds::HOST_TARGET)
                        .map_err(|e| format!("version = \"dev@{c}\": {e}"))?
                }),
                version: None,
                pinned: true,
                title: None,
                instead: None,
            }),
            Want::Pin(Build::Release(t)) => {
                Wanted::release(t, true).ok_or_else(|| format!("'{t}' is no version"))
            }
            Want::Release => {
                let t = self
                    .release
                    .get_or_insert_with(crate::builds::latest_tag)
                    .clone()
                    .map_err(|e| format!("cannot tell the latest release: {e}"))?;
                Wanted::release(&t, false).ok_or_else(|| format!("'{t}' is no version"))
            }
            Want::Dev => {
                let (c, title) = self
                    .dev
                    .get_or_insert_with(|| crate::builds::dev_newest(crate::builds::HOST_TARGET))
                    .clone()
                    .map_err(|e| format!("cannot tell the newest development build: {e}"))?;
                Ok(Wanted {
                    build: Build::Dev(c),
                    version: None,
                    pinned: false,
                    title,
                    instead: self.instead.clone(),
                })
            }
        }
    }
}

/// What has to change on one host. A pure function of the declaration, the host's state and the
/// version of this program.
pub fn plan_host(fleet: &Fleet, h: &HostSpec, st: &HostState, want: Option<&Wanted>) -> HostPlan {
    let mut steps = vec![];
    let mut notes = vec![];
    let mut desired = st.conf.clone();
    for (k, v) in &h.config {
        // Not in the job that also updates the host: the runyard there now checks every step
        // before it installs the new one, and refuses the whole job for a setting it does not
        // know. The sync after the update sets it.
        if k.name == GITHUB_SHARE && !st.knows_share {
            if v != k.default {
                notes.push(format!(
                    "{}: the host's runyard does not know this setting yet; once the host runs 0.24.0 or later, the next runyard sync sets it to {v}",
                    k.name
                ));
            }
            continue;
        }
        let (cur, _) = config::effective(&st.conf, k);
        if &cur != v {
            steps.push(Step::Config {
                key: k.name,
                from: cur,
                to: v.clone(),
            });
        }
        desired.values.insert(k.var.to_string(), v.clone());
    }
    // A setting the file does not declare is the default on the host: a value set there by hand
    // would otherwise go on working with nothing in the file to say so.
    for k in config::KEYS {
        if h.config.iter().any(|(x, _)| x.name == k.name) {
            continue;
        }
        let (cur, how) = config::effective(&st.conf, k);
        if how == "set" && cur != k.default {
            steps.push(Step::Config {
                key: k.name,
                from: cur.clone(),
                to: k.default.to_string(),
            });
            notes.push(format!(
                "{}: the host has {cur}, set there and not in the file; back to the default {} (declare it to keep it)",
                k.name, k.default
            ));
            desired
                .values
                .insert(k.var.to_string(), k.default.to_string());
        }
    }
    let mine: Vec<&RepoSpec> = fleet
        .repos
        .iter()
        .filter(|r| r.hosts.contains(&h.name))
        .collect();
    let mut have: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut records = st.records.clone();
    records.sort_by(|a, b| a.name.cmp(&b.name));
    for rec in &records {
        let Some(repo) = repo_of_url(&rec.url) else {
            notes.push(if rec.url.is_empty() {
                format!("{}: no repository in its record; left alone", rec.name)
            } else {
                format!(
                    "{}: registered to {} (not a repository); left alone",
                    rec.name, rec.url
                )
            });
            continue;
        };
        // an organization the file does not serve as a whole: as before serve, left alone
        if !repo.contains('/')
            && !fleet
                .repos
                .iter()
                .any(|r| r.full.eq_ignore_ascii_case(&repo))
        {
            notes.push(format!(
                "{}: registered to the organization {repo}, which the file does not serve; left alone",
                rec.name
            ));
            continue;
        }
        match mine.iter().find(|r| r.full.eq_ignore_ascii_case(&repo)) {
            Some(r) => match target::member_number(&r.base, &rec.name) {
                Some(n) => have.entry(r.full.clone()).or_default().push(n),
                None => steps.push(Step::Remove {
                    instance: rec.name.clone(),
                    repo: Some(repo),
                    why: "not named after its repository; replaced by the runners added above"
                        .into(),
                    after_add: Some(r.full.clone()),
                }),
            },
            None => steps.push(Step::Remove {
                instance: rec.name.clone(),
                repo: Some(repo),
                why: "not declared for this host".into(),
                after_add: None,
            }),
        }
    }
    // The host's labels change: its runners are registered again with the new ones (`add` does
    // so for each runner registered with other labels, when idle), so that CI_RUNS_ON finds them.
    let relabel: Option<String> = steps.iter().find_map(|s| match s {
        Step::Config { key, from, to } if *key == "labels" && from != to => Some(to.clone()),
        _ => None,
    });
    let mut in_sync = vec![];
    for r in &mine {
        let count = default_count(&desired, st.size);
        let mut nums = have.get(&r.full).cloned().unwrap_or_default();
        nums.sort_unstable();
        let want: Vec<u32> = (1..=count).collect();
        // registered on the host, but no longer on GitHub (st.gone, from GitHub): they cannot
        // sign in, so they are registered again; a host whose `add` cannot do that says so
        let mut gone: Vec<u32> = st
            .records
            .iter()
            .filter(|x| st.gone.contains(&x.name))
            .filter(|x| repo_of_url(&x.url).is_some_and(|u| u.eq_ignore_ascii_case(&r.full)))
            .filter_map(|x| target::member_number(&r.base, &x.name))
            .filter(|n| *n <= count)
            .collect();
        gone.sort_unstable();
        if !gone.is_empty() && relabel.is_none() {
            if st.can_reregister {
                steps.push(Step::Reregister {
                    repo: r.full.clone(),
                    base: r.base.clone(),
                    count,
                    members: gone.clone(),
                });
            } else {
                notes.push(format!(
                    "{}: GitHub no longer has the registration of {}, and the host's runyard cannot register them again; once the host runs 0.23.0 or later, runyard sync does",
                    r.full,
                    gone.iter()
                        .map(|n| format!("#{n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if nums == want {
            let mut old: Vec<u32> = st
                .records
                .iter()
                .filter(|x| !x.direct)
                .filter(|x| repo_of_url(&x.url).is_some_and(|u| u.eq_ignore_ascii_case(&r.full)))
                .filter_map(|x| target::member_number(&r.base, &x.name))
                .collect();
            old.sort_unstable();
            if let Some(l) = &relabel {
                steps.push(Step::Switch {
                    repo: r.full.clone(),
                    base: r.base.clone(),
                    count,
                    members: nums,
                    labels: Some(l.clone()),
                });
            } else if old.is_empty() {
                if gone.is_empty() {
                    in_sync.push((r.full.clone(), count, r.base.clone()));
                }
            } else {
                steps.push(Step::Switch {
                    repo: r.full.clone(),
                    base: r.base.clone(),
                    count,
                    members: old,
                    labels: None,
                });
            }
        } else {
            steps.push(Step::Add {
                repo: r.full.clone(),
                base: r.base.clone(),
                count,
                have: nums,
            });
        }
    }
    if let (Some(v), Some(w)) = (st.version.as_deref(), want) {
        match move_to(v, w) {
            Move::Stay => {}
            Move::Up | Move::Down => steps.push(Step::Update {
                from: v.to_string(),
                to: w.build.clone(),
                name: match &w.instead {
                    Some(i) => format!(
                        "{}, not {i}",
                        crate::builds::shown(&w.build, w.title.as_deref())
                    ),
                    None => crate::builds::shown(&w.build, w.title.as_deref()),
                },
                down: move_to(v, w) == Move::Down,
            }),
            Move::Newer => notes.push(format!(
                "runs {v}, newer than {} ({}); left as it is (version = \"{}\" in the declaration takes it there)",
                w.build.token(),
                match h.want {
                    Want::Dev => "the newest development build",
                    _ => "the latest release",
                },
                w.build.token().trim_start_matches('v'),
            )),
        }
    }
    // A new version that refused to take the host over until a person changes something: what.
    if let Some(d) = st.follow_last.as_deref().and_then(|l| {
        let mut w = l.splitn(3, ' ');
        let (t, r, d) = (w.next()?, w.next()?, w.next()?);
        (r == "blocked").then(|| format!("{d} (looked {t})"))
    }) {
        notes.push(d);
    }
    // Jobs warn when their repository's README lacks the keep-private badge: the list of those
    // this host serves. A repository whose README could not be read keeps what it had.
    if let Some(cur) = &st.unbadged {
        let to: BTreeSet<String> = fleet
            .repos
            .iter()
            .filter(|r| r.hosts.contains(&h.name))
            .flat_map(|r| {
                if r.full.contains('/') {
                    vec![r.full.to_ascii_lowercase()]
                } else {
                    r.group
                        .iter()
                        .map(|f| f.full.to_ascii_lowercase())
                        .collect()
                }
            })
            .filter(|r| match fleet.badges.get(r) {
                Some(has) => !has,
                None => cur.contains(r),
            })
            .collect();
        if &to != cur {
            steps.push(Step::Badges {
                from: cur.clone(),
                to,
            });
        }
    }
    // config first (the count can depend on it), then the additions (their tokens are fresh),
    // then removals (they may wait for a job), and the update last (it waits for every job)
    steps.sort_by_key(|s| match s {
        Step::Config { .. } | Step::Badges { .. } => 0,
        Step::Add { .. } | Step::Switch { .. } | Step::Reregister { .. } => 1,
        Step::Remove { .. } => 2,
        Step::Update { .. } => 3,
    });
    HostPlan {
        steps,
        in_sync,
        notes,
    }
}

fn range(n: u32) -> String {
    match n {
        0 => "none".into(),
        1 => "#1".into(),
        _ => format!("#1..{n}"),
    }
}

/// A step as the plan shows it: its verb and what it does.
pub fn describe_parts(s: &Step) -> (String, String) {
    let d = describe(s);
    match d.split_once(' ') {
        Some((verb, rest)) => (verb.to_string(), rest.trim_start().to_string()),
        None => (d, String::new()),
    }
}

pub fn describe(s: &Step) -> String {
    match s {
        Step::Config { key, from, to } => format!("config  {key}: {from} -> {to}"),
        // the repositories are named once, in the note below the plan
        Step::Badges { to, .. } if to.is_empty() => {
            "badge   no job warns of a missing keep-private badge any more".into()
        }
        Step::Badges { to, .. } => format!(
            "badge   the jobs of {} warn of the missing keep-private badge (see below)",
            count(to.len(), "repository", "repositories")
        ),
        Step::Update {
            from, name, down, ..
        } => format!(
            "{} {} -> {name} (after the running jobs)",
            if *down { "downgrade" } else { "update   " },
            crate::builds::version_name(from)
        ),
        Step::Remove {
            instance,
            repo,
            why,
            after_add,
        } => format!(
            "remove  {} ({}{why}{}; after its job if it has one)",
            crate::instance::display_of(instance),
            repo.as_deref()
                .map(|r| format!("{r}, "))
                .unwrap_or_default(),
            if after_add.is_some() {
                "; kept if they cannot be added"
            } else {
                ""
            }
        ),
        Step::Switch {
            repo,
            members,
            labels,
            ..
        } => format!(
            "switch  {repo}: {} registered again {} (each when idle)",
            members
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", "),
            match labels {
                Some(l) => format!("with the labels {l}"),
                None => "so that runyard keeps the actions/runner version".into(),
            }
        ),
        Step::Reregister { repo, members, .. } => format!(
            "register {repo}: {} again (GitHub no longer has {}; each when it is not running)",
            members
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", "),
            if members.len() == 1 {
                "its registration"
            } else {
                "their registrations"
            }
        ),
        Step::Add {
            repo, count, have, ..
        } => format!(
            "add     {repo}: {count} runner(s) {} (has {})",
            range(*count),
            if have.is_empty() {
                "none".to_string()
            } else {
                have.iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
    }
}

/// Where the declaration is: --file, else $RUNYARD_FILE, else ~/.config/runyard/runyard.toml
/// ($XDG_CONFIG_HOME is honoured). The names before 0.22, $RUNYARD_FLEET and fleet.toml, are
/// still read, with a note (old_name).
pub fn default_file() -> Option<PathBuf> {
    if let Some(f) = std::env::var_os("RUNYARD_FILE") {
        return Some(PathBuf::from(f));
    }
    if let Some(f) = std::env::var_os("RUNYARD_FLEET") {
        return Some(PathBuf::from(f));
    }
    let cfg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    let new = cfg.join("runyard/runyard.toml");
    let old = cfg.join("runyard/fleet.toml");
    Some(if !new.exists() && old.exists() {
        old
    } else {
        new
    })
}

/// What to say when the declaration was found by a name before 0.22.
fn old_name(given: bool, file: &Path) -> Option<String> {
    if given {
        return None;
    }
    if std::env::var_os("RUNYARD_FILE").is_none() && std::env::var_os("RUNYARD_FLEET").is_some() {
        return Some("RUNYARD_FLEET is now RUNYARD_FILE (0.22; the old name goes in 0.23)".into());
    }
    (file.file_name().is_some_and(|n| n == "fleet.toml")).then(|| {
        "rename it: git mv fleet.toml runyard.toml, commit, push (fleet.toml is read until 0.23)"
            .to_string()
    })
}

fn read_state(host: &str) -> Result<HostState, String> {
    let o = Captured::ssh(host, STATE_SCRIPT)?.output()?;
    let text = String::from_utf8_lossy(&o.stdout);
    if !o.status.success() || !text.contains("RUNYARD-VERSION") {
        let err = String::from_utf8_lossy(&o.stderr);
        return Err(format!(
            "cannot read the host's state over ssh ({})",
            err.lines().last().unwrap_or("no output").trim()
        ));
    }
    Ok(parse_state(&text))
}

/// "42 s", "3 min 5 s".
fn minutes(secs: u64) -> String {
    match secs / 60 {
        0 => format!("{secs} s"),
        m => format!("{m} min {} s", secs % 60),
    }
}

/// `read_state` over a connection that the later commands to the host share.
fn connect_and_read(host: &str) -> Result<(Option<Connection>, HostState), String> {
    let c = Connection::open(host)
        .map_err(|e| format!("cannot read the host's state over ssh ({e})"))?;
    Ok((c, read_state(host)?))
}

/// What `read` finds on each host, on all of them at the same time.
fn read_each<T: Send>(
    hosts: &[&HostSpec],
    read: impl Fn(&str) -> Result<T, String> + Sync,
) -> Vec<Result<T, String>> {
    std::thread::scope(|s| {
        let each: Vec<_> = hosts.iter().map(|h| s.spawn(|| read(&h.name))).collect();
        each.into_iter()
            .map(|t| {
                t.join()
                    .unwrap_or_else(|_| Err("internal error while reading its state".into()))
            })
            .collect()
    })
}

fn gh_out(args: &[&str]) -> Result<String, String> {
    let o = Captured::gh(args).output()?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr)
            .lines()
            .next()
            .unwrap_or("no output")
            .trim()
            .to_string())
    }
}

/// The labels the hosts carry by the declaration (the setting labels, or its default).
fn host_labels(h: &HostSpec) -> String {
    h.config
        .iter()
        .find(|(k, _)| k.kind == config::Kind::Labels)
        .map(|(_, v)| v.clone())
        .or_else(|| config::key("labels").ok().map(|k| k.default.to_string()))
        .unwrap_or_default()
}

/// The value of CI_RUNS_ON for a repository: GitHub's labels of every self-hosted Linux x64
/// runner and the labels its hosts carry. Hosts of one repository that carry different labels
/// are an error: a job would only ever go to some of them.
pub fn runs_on_of(fleet: &Fleet, r: &RepoSpec) -> Result<String, String> {
    let mut labels: Option<String> = None;
    for h in fleet.hosts.iter().filter(|h| r.hosts.contains(&h.name)) {
        let l = host_labels(h);
        match &labels {
            Some(x) if *x != l => {
                return Err(format!(
                    "{}: its hosts carry different labels ({x} and {l} on {})",
                    r.full, h.name
                ));
            }
            _ => labels = Some(l),
        }
    }
    let mut all: Vec<String> = ["self-hosted", "Linux", "X64"]
        .iter()
        .map(|x| x.to_string())
        .collect();
    all.extend(
        labels
            .unwrap_or_else(|| "runyard".into())
            .split(',')
            .filter(|l| !l.is_empty())
            .map(String::from),
    );
    serde_json::to_string(&all).map_err(|e| e.to_string())
}

/// CI_RUNS_ON of a repository: Ok(None) when it is not set.
fn runs_on_value(full: &str) -> Result<Option<String>, String> {
    match gh_out(&["variable", "get", "CI_RUNS_ON", "--repo", full]) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.to_ascii_lowercase().contains("not found") => Ok(None),
        Err(e) => Err(e),
    }
}

fn same_json(a: &str, b: &str) -> bool {
    let n = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    n(a) == n(b)
}

/// Is the declaration file committed? A warning only: the file is what counts.
fn uncommitted(file: &Path) -> bool {
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return false;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain", "--"])
        .arg(name)
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| !o.stdout.is_empty())
}

pub struct Opts {
    pub file: Option<PathBuf>,
    pub only_host: Option<String>,
    pub yes: bool,
    pub watch: bool,
    pub cancel: bool,
    pub wait_timeout: u64,
    /// Do not fetch the configuration repository first (the checks use what was fetched before).
    pub no_fetch: bool,
    /// Change the hosts even though this runyard was built locally.
    pub allow_local_build: bool,
    /// Do not ask rdap.org who holds an address past a host's router.
    pub no_rdap: bool,
    /// Show the details: each setting with its default and origin, each repository, each check
    /// of a build.
    pub verbose: bool,
}

/// Set when sync runs itself again after it updated runyard here: it does not offer it again.
const SELF_UPDATED: &str = "RUNYARD_SYNC_UPDATED_HERE";

/// Whether the address past a router must not be sent to rdap.org: `--no-rdap`, or the
/// variable RUNYARD_NO_RDAP set to anything but empty and 0.
fn rdap_off(o: &Opts) -> bool {
    rdap_off_by(o.no_rdap, std::env::var("RUNYARD_NO_RDAP").ok().as_deref())
}

fn rdap_off_by(flag: bool, var: Option<&str>) -> bool {
    flag || var.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether to make the planned changes: asked on a terminal (y/N), done with --yes, only shown
/// when there is no one to ask.
fn wants_changes(o: &Opts) -> bool {
    o.yes || std::io::IsTerminal::is_terminal(&std::io::stdin())
}

/// How a host's part of a sync ended, as the last lines show it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    /// The view was closed; it goes on on the host.
    Running,
    Failed,
}

struct Live<'a> {
    spec: &'a HostSpec,
    state: HostState,
    plan: HostPlan,
}

/// The declaration and what to say about its name (old_name).
pub fn load(given: Option<&Path>) -> Result<(PathBuf, Fleet, Option<String>), String> {
    let file = given
        .map(Path::to_path_buf)
        .or_else(default_file)
        .ok_or("cannot tell where the declaration is; pass --file")?;
    let text = std::fs::read_to_string(&file).map_err(|e| {
        format!(
            "cannot read {}: {e}. Clone your private configuration repository to ~/.config/runyard (or pass --file); docs/sync.md shows the format.",
            file.display()
        )
    })?;
    let note = old_name(given.is_some(), &file);
    let fleet = parse(&text).map_err(|e| {
        if let Some(n) = &note {
            crate::out::error(&format!("note: {n}"));
        }
        format!("{}: {e}", file.display())
    })?;
    Ok((file, fleet, note))
}

/// `load` for a sync: the host it is asked for must be in the file.
fn load_for(o: &Opts) -> Result<(PathBuf, Fleet, Option<String>), String> {
    let (file, fleet, note) = load(o.file.as_deref())?;
    if let Some(h) = &o.only_host
        && !fleet.hosts.iter().any(|x| &x.name == h)
    {
        return Err(format!("{h} is not one of the hosts in {}", file.display()));
    }
    Ok((file, fleet, note))
}

fn chosen<'a>(fleet: &'a Fleet, o: &Opts) -> Vec<&'a HostSpec> {
    fleet
        .hosts
        .iter()
        .filter(|h| o.only_host.as_ref().is_none_or(|x| x == &h.name))
        .collect()
}

/// `sync --watch` / `sync --cancel`: on each host of the file (or --host).
fn control(o: &Opts) -> Result<i32, String> {
    let (_, fleet, _) = load_for(o)?;
    let mut code = 0;
    for h in chosen(&fleet, o) {
        let state = read_state(&h.name);
        let prog = state.as_ref().map(|s| s.program()).unwrap_or("runyard");
        let cmd = if o.cancel {
            format!("sudo {prog} host sync-cancel")
        } else {
            format!("{prog} host sync-follow")
        };
        let mut rp = Report::stdout(o.verbose);
        rp.heading(&h.name, None);
        rp.flush();
        let st = match &state {
            Ok(s) if !o.cancel => follow_sync(&h.name, s, &mut rp)?,
            _ => Interactive::ssh(&h.name, &cmd).status()?,
        };
        if !st.success() {
            code = 1;
        }
    }
    Ok(code)
}

/// Look through each owner served as a whole (discover.rs). Err lists what went wrong.
type Looked = (
    BTreeMap<String, Vec<crate::cli::discover::Found>>,
    BTreeSet<String>,
);

fn look_owners(owners: &BTreeSet<String>, rp: &mut Report) -> Result<Looked, Vec<String>> {
    use crate::cli::discover::{self, OwnerKind};
    let mut found = BTreeMap::new();
    let mut orgs = BTreeSet::new();
    let mut bad = vec![];
    if owners.is_empty() {
        return Ok((found, orgs));
    }
    let have: BTreeSet<String> = serde_json::from_str::<Vec<String>>(RUNS_ON)
        .unwrap_or_default()
        .into_iter()
        .map(|l| l.to_ascii_lowercase())
        .collect();
    let ours: BTreeSet<String> = have
        .iter()
        .filter(|l| !["self-hosted", "linux", "x64"].contains(&l.as_str()))
        .cloned()
        .collect();
    let gh = discover::GhCli;
    for o in owners {
        match discover::owner_kind(&gh, o) {
            Ok(kind @ (OwnerKind::Me | OwnerKind::Organization)) => {
                match discover::look(&gh, o, kind, &have, &ours) {
                    Ok(l) => {
                        rp.ok(&format!(
                            "{o}{}: {} of {} want these runners",
                            if kind == OwnerKind::Organization {
                                " (organization)"
                            } else {
                                ""
                            },
                            count(l.found.len(), "repository", "repositories"),
                            count(l.looked, "private repository", "private repositories"),
                        ));
                        for f in &l.found {
                            rp.detail(&format!("{} ({})", f.full, f.why));
                        }
                        found.insert(o.clone(), l.found);
                        if kind == OwnerKind::Organization {
                            orgs.insert(o.clone());
                        }
                    }
                    Err(e) => {
                        bad.push(format!("cannot look through the repositories of {o}: {e}"))
                    }
                }
            }
            Ok(OwnerKind::OtherUser) => bad.push(format!(
                "{o} is not the account gh is signed in as: only your own private repositories can be looked through; list its repositories as {o}/<repo>"
            )),
            Err(e) => bad.push(format!("cannot tell what {o} is: {e}")),
        }
    }
    if bad.is_empty() {
        Ok((found, orgs))
    } else {
        Err(bad)
    }
}

pub fn run(o: &Opts) -> Result<i32, String> {
    if o.watch || o.cancel {
        return control(o);
    }
    let mut rp = Report::stdout(o.verbose);
    let (file, mut fleet, mut note) = load_for(o)?;
    rp.heading("sync", Some(&crate::ui::tilde(&file)));
    let origin = format!(
        "this runyard: {} ({})",
        env!("RUNYARD_VERSION_LONG"),
        crate::builds::origin()
    );
    if crate::builds::is_local_build() {
        rp.warn(&origin);
    } else {
        rp.aside(&origin);
    }
    let mut facts = crate::cli::confrepo::look(&file, !o.no_fetch);
    // only behind what was pushed: brought forward here (nothing of this checkout is lost)
    if let Some(f) = facts.as_ref().filter(|f| f.only_behind())
        && let Some(to) = f.default.clone()
    {
        match crate::cli::confrepo::fast_forward(&file, &to) {
            Ok(did) => {
                rp.ok(&format!("pulled {did}"));
                (_, fleet, note) = load_for(o)?;
                // looked at again as it is now (origin was just fetched)
                facts = crate::cli::confrepo::look(&file, false).map(|mut f| {
                    f.default.get_or_insert(to);
                    f
                });
            }
            Err(e) => rp.warn(&format!("could not bring it up to date: {e}")),
        }
    }
    if let Some(n) = note {
        rp.warn(&n);
    }
    match facts {
        Some(facts) => {
            let (stop, note) = crate::cli::confrepo::verdict(&facts);
            if o.no_fetch {
                rp.warn("not fetched (--no-fetch): the checks below use what was fetched before");
            }
            for n in &note {
                rp.warn(n);
            }
            if !stop.is_empty() {
                for s in &stop {
                    rp.fail(s);
                }
                return Ok(rp.verdict(
                    false,
                    "nothing was changed: the declaration's checkout is not what was pushed",
                    Some("fix it as said above, then runyard sync"),
                ));
            }
        }
        None => {
            if uncommitted(&file) {
                rp.warn("the file has changes that are not committed (they are used anyway)");
            }
            rp.warn(
                "the declaration is not in a git repository with a remote named origin, so whether it is up to date was not checked",
            );
        }
    }
    // the newest of what is on the default branch, for this machine and the hosts on dev
    let mut instead = None;
    if !crate::builds::is_release_build() || fleet.hosts.iter().any(|h| h.want == Want::Dev) {
        instead = crate::builds::wait_for_main_dev(&mut |s| {
            rp.aside(s);
            rp.flush();
        })?;
    }
    // this machine first: a newer runyard here plans and installs the hosts' (it is run again)
    let newer = if std::env::var_os(SELF_UPDATED).is_none() {
        crate::cli::update::newer_here().map_err(|e| {
            format!("cannot tell whether a newer runyard is published for this machine ({e}); nothing was changed")
        })?
    } else {
        None
    };
    if let Some(n) = newer {
        rp.heading(
            "this machine",
            Some(&crate::builds::version_name(env!("RUNYARD_VERSION_LONG"))),
        );
        rp.plan(
            "update",
            &format!(
                "{} -> {} (then this sync goes on with it)",
                crate::builds::version_name(env!("RUNYARD_VERSION_LONG")),
                n.name
            ),
        );
        rp.flush();
        let go = if o.yes {
            true
        } else if wants_changes(o) {
            crate::cli::admin::confirm(&format!("Update runyard here to {}?", n.name))?
        } else {
            false
        };
        if go {
            let dest = crate::cli::update::install_here(&n, &mut rp)?;
            rp.flush();
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new(&dest)
                .args(std::env::args_os().skip(1))
                .env(SELF_UPDATED, "1")
                .exec();
            return Err(format!("cannot run {}: {err}", dest.display()));
        }
        rp.aside("this machine keeps its runyard; the hosts are planned with it");
    }
    // Owners served as a whole: look through their private repositories (gh, read only). If a
    // look fails, nothing changes: a missing answer must not remove a repository's runners.
    let (found, orgs) = match look_owners(&fleet.owners(), &mut rp) {
        Ok(f) => f,
        Err(bad) => {
            for b in &bad {
                rp.fail(b);
            }
            return Ok(rp.verdict(
                false,
                "nothing was changed: an owner's repositories could not be looked through",
                Some("check gh (gh auth status), then runyard sync"),
            ));
        }
    };
    if let Err(e) = fleet.expand(&found, &orgs) {
        rp.fail(&format!("{}: {e}", file.display()));
        return Ok(rp.verdict(
            false,
            "nothing was changed",
            Some(&format!(
                "fix {} as said above, then runyard sync",
                file.display()
            )),
        ));
    }
    for w in &fleet.warnings {
        rp.warn(w);
    }

    // Every declared repository must be private (or internal) and visible to gh: a typo must not
    // turn into the removal of the runners of the real repository.
    let mut bad = vec![];
    // (an organization's repositories come from its list of private repositories)
    for r in fleet.repos.iter().filter(|r| r.full.contains('/')) {
        match gh_out(&["api", &format!("repos/{}", r.full), "--jq", ".visibility"]) {
            Ok(v) if v == "public" => bad.push(format!(
                "{} is public; lab runners are for private repositories (anyone could run jobs on them from a fork)",
                r.full
            )),
            Ok(_) => {}
            Err(e) => bad.push(format!(
                "cannot see {} with gh ({e}); a typo, or no access?",
                r.full
            )),
        }
    }
    if !bad.is_empty() {
        for b in &bad {
            rp.fail(b);
        }
        return Ok(rp.verdict(
            false,
            "nothing was changed: a declared repository is public or cannot be seen",
            Some(&format!(
                "fix {} as said above, then runyard sync",
                file.display()
            )),
        ));
    }

    // The keep-private badge in each README: suggested here, and the hosts' jobs warn without it.
    let mut lacking = vec![];
    for full in fleet.served_repos() {
        match gh_out(&[
            "api",
            &format!("repos/{full}/readme"),
            "-H",
            "Accept: application/vnd.github.raw",
        ]) {
            Ok(text) => {
                let has = crate::keep_private::has(&text);
                if !has {
                    lacking.push((full.clone(), crate::keep_private::style_of(&text)));
                }
                fleet.badges.insert(full.to_ascii_lowercase(), has);
            }
            Err(e) if e.contains("404") || e.contains("Not Found") => {
                lacking.push((full.clone(), "flat"));
                fleet.badges.insert(full.to_ascii_lowercase(), false);
            }
            // not known: the hosts keep what they had, and that is said
            Err(e) => rp.warn(&format!(
                "cannot read the README of {full} ({e}); the hosts keep what they knew of its keep-private badge"
            )),
        }
    }

    let mut code = 0;
    let mut live: Vec<Live> = vec![];
    let mut unreached: Vec<String> = vec![];
    let mut newest = Newest {
        instead,
        ..Newest::default()
    };
    // what GitHub has of each repository's runners, asked once for every host
    let mut on_github: BTreeMap<String, Result<BTreeSet<String>, String>> = BTreeMap::new();
    let hosts = chosen(&fleet, o);
    let clock = std::time::Instant::now();
    let states = read_each(&hosts, connect_and_read);
    // one connection to each host, kept to the end of this sync
    let mut connections = vec![];
    let mut took = vec![("reading the hosts", clock.elapsed())];
    for (h, state) in hosts.into_iter().zip(states) {
        match state {
            Ok((connection, mut state)) => {
                connections.extend(connection);
                let mut unknown = vec![];
                state.gone = gone_on_github(&fleet, h, &state, &mut on_github, &mut unknown);
                let want = newest.wanted(&h.want);
                if let Err(e) = &want {
                    rp.warn(&format!("{}: {e}; its runyard is left as it is", h.name));
                }
                let plan = plan_host(&fleet, h, &state, want.as_ref().ok());
                print_host(&mut rp, h, &state, &plan);
                for u in &unknown {
                    rp.warn(u);
                }
                past_the_router(&mut rp, h, &state, !rdap_off(o));
                if let Some(m) = other_machine_name(&h.name, &state) {
                    rp.warn(&format!(
                        "the machine calls itself '{m}', not '{}': its runners are named {m}-<n> on GitHub (is this the machine you mean?)",
                        h.name
                    ));
                }
                live.push(Live {
                    spec: h,
                    state,
                    plan,
                });
            }
            Err(e) => {
                rp.heading(&h.name, None);
                rp.fail(&format!("{e}; this host is skipped"));
                unreached.push(h.name.clone());
                code = 1;
            }
        }
    }

    // Runners are named on GitHub after the machine (`<name>-<n>`) and registered with
    // --replace: two hosts with one machine name would take each other's registrations.
    // With --host, the other hosts of the file are asked their names too: the one host must
    // not be named like one of them. One that cannot be reached is said, and not compared.
    let mut others: Vec<(&str, HostState)> = vec![];
    if o.only_host.is_some() {
        let rest: Vec<&HostSpec> = fleet
            .hosts
            .iter()
            .filter(|h| !live.iter().any(|l| l.spec.name == h.name))
            .filter(|h| !unreached.contains(&h.name))
            .collect();
        let states = read_each(&rest, read_state);
        for (h, state) in rest.into_iter().zip(states) {
            match state {
                Ok(st) => others.push((h.name.as_str(), st)),
                Err(e) => rp.warn(&format!(
                    "{}: {e}; its machine name could not be compared with this host's",
                    h.name
                )),
            }
        }
    }
    let named = || {
        live.iter()
            .map(|l| (l.spec.name.as_str(), &l.state))
            .chain(others.iter().map(|(n, st)| (*n, st)))
    };
    let clashes = same_machine_names(named());
    let copies = same_machine_ids(named());
    if !clashes.is_empty() || !copies.is_empty() {
        for c in clashes.iter().chain(&copies) {
            rp.fail(c);
        }
        return Ok(if clashes.is_empty() {
            rp.verdict(
                false,
                "nothing was changed: two hosts are copies of one disk",
                Some("install the copy again from the installer (not from the other's disk), then runyard init --host <host> and runyard sync"),
            )
        } else {
            rp.verdict(
                false,
                "nothing was changed: two hosts have the same machine name",
                Some("give each host a name of its own (sudo hostnamectl set-hostname <name>), then runyard sync"),
            )
        });
    }

    // GitHub: the runner groups of organizations (settings of the organization: listed first),
    // CI_RUNS_ON of the declared repositories, and registrations to delete.
    let mut vars = vec![];
    rp.heading("GitHub", None);
    let gh = crate::cli::discover::GhCli;
    let mut group_changes: Vec<(String, Vec<crate::orggroup::Change>)> = vec![];
    for r in fleet.repos.iter().filter(|r| !r.full.contains('/')) {
        match crate::orggroup::read(&gh, &r.full) {
            Ok(g) => {
                let ch = crate::orggroup::plan(g.as_ref(), &r.group);
                if ch.is_empty() {
                    rp.ok(&format!(
                        "{}: runner group {} selects only its private repositories that want these runners",
                        r.full,
                        crate::orggroup::GROUP
                    ));
                }
                for c in &ch {
                    rp.plan("org", &c.describe(&r.full));
                }
                if !ch.is_empty() {
                    group_changes.push((r.full.clone(), ch));
                }
            }
            Err(e) => {
                rp.fail(&format!("{}: {e}", r.full));
                return Ok(rp.verdict(
                    false,
                    "nothing was changed: a runner group could not be read",
                    Some("check gh's access to the organization, then runyard sync"),
                ));
            }
        }
    }
    for r in fleet.repos.iter().filter(|r| r.runs_on) {
        if o.only_host.as_ref().is_some_and(|h| !r.hosts.contains(h)) {
            continue;
        }
        let want = match runs_on_of(&fleet, r) {
            Ok(w) => w,
            Err(e) => {
                rp.fail(&e);
                return Ok(rp.verdict(
                    false,
                    "nothing was changed: the hosts of a repository carry different labels",
                    Some("give those hosts the same labels in the declaration, then runyard sync"),
                ));
            }
        };
        // an organization's variable goes to each repository its group selects
        let targets: Vec<String> = if r.full.contains('/') {
            vec![r.full.clone()]
        } else {
            r.group.iter().map(|f| f.full.clone()).collect()
        };
        for full in targets {
            match runs_on_value(&full) {
                Ok(Some(v)) if same_json(&v, &want) => rp.same(Same::Variable {
                    repo: full,
                    name: "CI_RUNS_ON".into(),
                }),
                Ok(cur) => {
                    rp.plan(
                        "set",
                        &format!(
                            "{full}: CI_RUNS_ON={want} (now {})",
                            cur.as_deref().unwrap_or("unset")
                        ),
                    );
                    vars.push((full, want.clone()));
                }
                Err(e) => {
                    rp.plan(
                        "set",
                        &format!("{full}: CI_RUNS_ON={want} (could not read it: {e})"),
                    );
                    vars.push((full, want.clone()));
                }
            }
        }
    }
    // Repositories that lose their runners on every host: CI_RUNS_ON goes first, so that new jobs
    // go to GitHub-hosted runners while the old runners finish theirs.
    let undeclared: BTreeSet<String> = live
        .iter()
        .flat_map(|l| l.plan.steps.iter())
        .filter_map(|s| match s {
            Step::Remove { repo: Some(r), .. }
                if r.contains('/')
                    && !fleet.repos.iter().any(|x| x.full.eq_ignore_ascii_case(r)) =>
            {
                Some(r.clone())
            }
            _ => None,
        })
        .collect();
    for r in &undeclared {
        rp.plan(
            "delete",
            &format!("{r}: CI_RUNS_ON (not declared any more; before its runners are removed)"),
        );
        rp.note(r, crate::keep_private::BEFORE_PUBLIC, None);
    }
    // said once for the repositories whose READMEs take the same line
    for (full, style) in &lacking {
        rp.note(
            full,
            "no keep-private badge in the README (its jobs warn until it has one); paste:",
            Some(&crate::keep_private::markdown(style)),
        );
    }
    // A repository the hosts served before is to stay private too.
    let declared: BTreeSet<String> = fleet
        .served_repos()
        .iter()
        .map(|r| r.to_ascii_lowercase())
        .collect();
    let before: BTreeSet<&String> = live
        .iter()
        .flat_map(|l| l.state.served.iter())
        .filter(|r| !declared.contains(*r) && !undeclared.iter().any(|u| u.eq_ignore_ascii_case(r)))
        .collect();
    for full in before {
        if let Ok(v) = gh_out(&["api", &format!("repos/{full}"), "--jq", ".visibility"])
            && v == "public"
        {
            rp.warn(&format!(
                "{full} had runners on your hosts and is now public: its run logs name them. Delete its workflow runs (gh run list -R {full}, gh run delete), or make it private again"
            ));
        }
    }
    let pending: usize = live.iter().map(|l| l.state.pending.len()).sum();
    for l in &live {
        for p in &l.state.pending {
            rp.plan(
                "delete",
                &format!(
                    "runner {} of {} on GitHub (removed on {} after its token had expired)",
                    p.runner_name,
                    repo_of_url(&p.url).unwrap_or_else(|| p.url.clone()),
                    l.spec.name
                ),
            );
        }
    }

    let host_steps: usize = live.iter().map(|l| l.plan.steps.len()).sum();
    let n = host_steps
        + vars.len()
        + undeclared.len()
        + pending
        + group_changes.iter().map(|(_, c)| c.len()).sum::<usize>();
    if n == 0 {
        return Ok(if code == 0 {
            rp.verdict(true, "everything is as declared", None)
        } else {
            rp.verdict(
                false,
                "a host could not be read (above); the others are as declared",
                Some("runyard doctor --host <host>"),
            )
        });
    }
    // the tests' builds are local too: they see this stop only when they ask for it
    let gate =
        !crate::host::testing() || crate::host::test_env("RUNYARD_TEST_LOCAL_GATE").is_some();
    if crate::builds::is_local_build() && !o.allow_local_build && gate {
        rp.verdict(
            false,
            &format!(
                "{} planned; nothing was changed: this runyard was built locally, not published. Install a published one (runyard update), or pass --allow-local-build to use this one",
                count(n, "change", "changes")
            ),
            Some("runyard update"),
        );
        return Ok(1);
    }
    if !wants_changes(o) {
        rp.verdict(
            false,
            &format!(
                "{} planned; nothing was changed (no terminal to ask)",
                count(n, "change", "changes")
            ),
            Some("runyard sync --yes"),
        );
        return Ok(1);
    }
    for l in &live {
        if l.plan.steps.is_empty() && l.state.pending.is_empty() {
            continue;
        }
        if !l.state.new_enough() {
            rp.fail(&format!(
                "{} has {}; sync needs {}.{}.{} or newer there. Install it again first: runyard init --host {}",
                l.spec.name,
                l.state.version.as_deref().unwrap_or("no runyard"),
                MIN_HOST_VERSION.0,
                MIN_HOST_VERSION.1,
                MIN_HOST_VERSION.2,
                l.spec.name
            ));
            return Ok(rp.verdict(
                false,
                "nothing was changed",
                Some(&format!(
                    "runyard init --host {}, then runyard sync",
                    l.spec.name
                )),
            ));
        }
        if let Some(s) = &l.state.sync_running {
            rp.fail(&format!(
                "a sync is running on {} ({s}); watch it with sync --watch --host {}",
                l.spec.name, l.spec.name
            ));
            return Ok(rp.verdict(
                false,
                "nothing was changed: a sync is running",
                Some(&format!("runyard sync --watch --host {}", l.spec.name)),
            ));
        }
    }
    rp.flush();
    rp.raw(b"\n");
    if !o.yes && !crate::cli::admin::confirm(&format!("Make {}?", count(n, "change", "changes")))? {
        return Ok(rp.verdict(
            false,
            "cancelled; nothing was changed",
            Some("runyard sync again when you want these changes"),
        ));
    }

    // the passwords now, while a person is here: from here on nothing waits for one
    let to_change: Vec<&Live> = live
        .iter()
        .filter(|l| !l.plan.steps.is_empty() || !l.state.pending.is_empty())
        .collect();
    let sudo = ask_passwords(
        to_change
            .iter()
            .filter(|l| starts_at_once(&l.state))
            .map(|l| l.spec.name.as_str())
            .collect(),
        &mut rp,
    )?;
    if sudo.len() == to_change.len() && !sudo.is_empty() {
        if sudo.values().all(|s| matches!(s, Sudo::GivenUp)) {
            return Ok(rp.verdict(
                false,
                "no host has a password that sudo takes; nothing was changed",
                Some("runyard sync again when you have it"),
            ));
        }
        rp.ok("nothing more is asked from here on; you can leave this running");
    }

    // the groups first: an organization runner registers into its group
    for (org, ch) in &group_changes {
        match crate::orggroup::apply(&gh, org, ch) {
            Ok(()) => {
                for c in ch {
                    rp.ok(&c.describe(org));
                }
            }
            Err(e) => {
                rp.fail(&format!(
                    "{org}: could not change the runner group {} ({e}); nothing else was changed",
                    crate::orggroup::GROUP
                ));
                return Ok(1);
            }
        }
    }
    for r in &undeclared {
        match gh_out(&["variable", "delete", "CI_RUNS_ON", "--repo", r]) {
            Ok(_) => rp.ok(&format!("{r}: deleted CI_RUNS_ON")),
            Err(e) if e.to_ascii_lowercase().contains("not found") => {
                rp.ok(&format!("{r}: has no CI_RUNS_ON"))
            }
            Err(e) => {
                rp.fail(&format!(
                    "{r}: could not delete CI_RUNS_ON ({e}); its runners are kept for now"
                ));
                return Ok(1);
            }
        }
    }
    for (full, want) in &vars {
        match gh_out(&[
            "variable",
            "set",
            "CI_RUNS_ON",
            "--repo",
            full,
            "--body",
            want,
        ]) {
            Ok(_) => rp.ok(&format!("{full}: set CI_RUNS_ON={want}")),
            Err(e) => {
                rp.fail(&format!("{full}: could not set CI_RUNS_ON ({e})"));
                code = 1;
            }
        }
    }

    // What each host needs is made ready first, on all of them at the same time. Then a job is
    // started on every host with the password typed for it before (a host that asks for its own, right
    // after one another), and then the jobs are shown: closing the view stops nothing.
    let mut started = vec![];
    let mut todo: Vec<(&Live, Vec<String>)> = vec![];
    // the host whose heading came last: what follows it is read as that host's
    let mut last_heading: Option<&str> = None;
    let mut results: Vec<(String, Outcome, String)> = vec![];
    for l in &live {
        let mut forget = vec![];
        for p in &l.state.pending {
            match delete_on_github(p) {
                Ok(Deleted::Now) => {
                    rp.ok(&format!("deleted runner {} on GitHub", p.runner_name));
                    forget.push(p.instance.clone());
                }
                Ok(Deleted::Gone) => {
                    rp.ok(&format!(
                        "runner {} was no longer on GitHub; nothing to delete",
                        p.runner_name
                    ));
                    forget.push(p.instance.clone());
                }
                Ok(Deleted::Left(why)) => {
                    rp.warn(&format!(
                        "runner {} of {} was not deleted on GitHub: {why}",
                        p.runner_name,
                        crate::instance::display_of(&p.instance)
                    ));
                    forget.push(p.instance.clone());
                }
                Err(e) => {
                    rp.fail(&format!(
                        "could not delete runner {} on GitHub: {e}",
                        p.runner_name
                    ));
                    code = 1;
                }
            }
        }
        if l.plan.steps.is_empty() && forget.is_empty() {
            results.push((
                l.spec.name.clone(),
                Outcome::Done,
                format!(
                    "{}, as declared",
                    l.state
                        .version
                        .as_deref()
                        .map(crate::builds::version_name)
                        .unwrap_or_default()
                ),
            ));
            continue;
        }
        if matches!(sudo.get(&l.spec.name), Some(Sudo::GivenUp)) {
            results.push((
                l.spec.name.clone(),
                Outcome::Failed,
                "no password that sudo takes there; nothing was changed".into(),
            ));
            continue;
        }
        todo.push((l, forget));
    }
    if !todo.is_empty() {
        let clock = std::time::Instant::now();
        let ready = make_ready(&fleet, &todo, o.wait_timeout, &mut rp);
        took.push(("making them ready", clock.elapsed()));
        let said = start_with_passwords(&todo, &ready, &sudo);
        for (((l, _), ready), said) in todo.iter().zip(ready).zip(said) {
            rp.heading(&l.spec.name, None);
            last_heading = Some(&l.spec.name);
            match ready.and_then(|r| match said {
                Some(said) => started_with_password(r, said, &mut rp),
                None => start_host(l, r, &mut rp),
            }) {
                Ok(Start::Follow) => started.push(*l),
                Ok(Start::Finished) => {
                    let (how, text) = made(l, l.plan.steps.len());
                    results.push((l.spec.name.clone(), how, text));
                }
                // said once, with the other hosts' results below
                Err(e) => results.push((l.spec.name.clone(), Outcome::Failed, e)),
            }
        }
    }
    let clock = std::time::Instant::now();
    for l in &started {
        // each host was started under its heading, and others may have been started since:
        // its output follows under its own heading again
        if last_heading != Some(l.spec.name.as_str()) {
            rp.heading(&l.spec.name, None);
            last_heading = Some(&l.spec.name);
        }
        rp.flush();
        let s = follow_sync(&l.spec.name, &l.state, &mut rp)?;
        let (how, made) = made(l, l.plan.steps.len());
        results.push(match s.code() {
            Some(0) => (l.spec.name.clone(), how, made),
            // the view was closed; the sync goes on
            Some(130) => (
                l.spec.name.clone(),
                Outcome::Running,
                format!(
                    "under way on the host (runyard sync --host {} --watch)",
                    l.spec.name
                ),
            ),
            _ => (
                l.spec.name.clone(),
                Outcome::Failed,
                "a step failed (above)".into(),
            ),
        });
    }
    for h in unreached {
        results.push((
            h,
            Outcome::Failed,
            "not reached; nothing was changed there".into(),
        ));
    }
    if !started.is_empty() {
        took.push(("the changes on the hosts", clock.elapsed()));
        let each: Vec<String> = took
            .iter()
            .map(|(what, d)| format!("{what} {}", minutes(d.as_secs())))
            .collect();
        rp.raw(b"\n");
        rp.aside(&format!("time: {}", each.join(", ")));
    }
    // One line a host, then the verdict; for one host, the verdict alone.
    let only = (results.len() == 1 && code == 0)
        .then(|| results.first())
        .flatten()
        .filter(|(_, o, _)| *o == Outcome::Done)
        .map(|(h, _, what)| format!("{h}: {what}"));
    if let Some(line) = only {
        return Ok(rp.verdict(true, &line, None));
    }
    rp.heading("result", None);
    for (h, o, what) in &results {
        match o {
            Outcome::Done => rp.ok(&format!("{h}: {what}")),
            Outcome::Running => rp.warn(&format!("{h}: {what}")),
            Outcome::Failed => rp.fail(&format!("{h}: {what}")),
        }
    }
    let not = |w: Outcome| {
        results
            .iter()
            .filter(|(_, o, _)| *o == w)
            .map(|(h, _, _)| h.as_str())
            .collect::<Vec<_>>()
    };
    let (failed, running) = (not(Outcome::Failed), not(Outcome::Running));
    Ok(if !failed.is_empty() || code != 0 {
        rp.verdict(
            false,
            &format!(
                "not as declared: {}",
                if failed.is_empty() {
                    "see above".to_string()
                } else {
                    failed.join(", ")
                }
            ),
            Some("runyard sync again: it plans only what is left"),
        )
    } else if !running.is_empty() {
        rp.verdict(
            false,
            &format!("still running on {}", running.join(", ")),
            Some("runyard sync --watch"),
        )
    } else {
        rp.verdict(
            true,
            &format!("{} as declared", count(results.len(), "host", "hosts")),
            None,
        )
    })
}

/// What became of a registration that sync was to delete on GitHub.
#[derive(Debug, PartialEq, Eq)]
enum Deleted {
    /// Deleted now.
    Now,
    /// Not on GitHub any more (deleted by hand, or by GitHub after 14 days offline).
    Gone,
    /// Left on GitHub, with why: it could not be told to be this registration.
    Left(String),
}

fn not_found(e: &str) -> bool {
    e.contains("404") || e.contains("Not Found")
}

/// Delete a runner registration on GitHub (gh on this machine): by its id, which no other
/// registration ever has. A record from before 0.23 names it only: that is deleted only while
/// the repository is still known by the name it was registered to. After a rename the old name
/// leads to the renamed repository, where the runner of that name can be another one of this
/// host's (runners are named after the machine): such a record is left alone, and said.
fn delete_on_github(p: &Pending) -> Result<Deleted, String> {
    let repo = repo_of_url(&p.url).ok_or_else(|| format!("not a repository: {}", p.url))?;
    if p.runner_name.is_empty()
        || !p
            .runner_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        return Err(format!("unexpected runner name '{}'", p.runner_name));
    }
    let base = if repo.contains('/') {
        format!("repos/{repo}")
    } else {
        format!("orgs/{repo}")
    };
    if let Some(id) = p.runner_id {
        let name = match gh_out(&[
            "api",
            &format!("{base}/actions/runners/{id}"),
            "--jq",
            ".name",
        ]) {
            Ok(n) => n,
            Err(e) if not_found(&e) => return Ok(Deleted::Gone),
            Err(e) => return Err(e),
        };
        if !name.eq_ignore_ascii_case(&p.runner_name) {
            return Ok(Deleted::Left(format!(
                "GitHub's runner {id} is named {name}, not {}",
                p.runner_name
            )));
        }
        return match gh_out(&[
            "api",
            "-X",
            "DELETE",
            &format!("{base}/actions/runners/{id}"),
        ]) {
            Ok(_) => Ok(Deleted::Now),
            Err(e) if not_found(&e) => Ok(Deleted::Gone),
            Err(e) => Err(e),
        };
    }
    if repo.contains('/') {
        let now = gh_out(&["api", &base, "--jq", ".full_name"])?;
        if !now.eq_ignore_ascii_case(&repo) {
            return Ok(Deleted::Left(format!(
                "{repo} is now {now}, where a runner named {} may be another one of the host's; the record does not say which registration it was (before 0.23). Delete it on GitHub by hand if it is not in use, or GitHub deletes it after 14 days offline",
                p.runner_name
            )));
        }
    }
    for page in 1..=10 {
        let ids = gh_out(&[
            "api",
            &format!("{base}/actions/runners?per_page=100&page={page}"),
            "--jq",
            &format!(".runners[] | select(.name == \"{}\") | .id", p.runner_name),
        ])?;
        if let Some(id) = ids.lines().next().map(str::trim).filter(|x| !x.is_empty()) {
            if !id.chars().all(|c| c.is_ascii_digit()) {
                return Err(format!("unexpected runner id '{id}'"));
            }
            gh_out(&[
                "api",
                "-X",
                "DELETE",
                &format!("{base}/actions/runners/{id}"),
            ])?;
            return Ok(Deleted::Now);
        }
        let count = gh_out(&[
            "api",
            &format!("{base}/actions/runners?per_page=100&page={page}"),
            "--jq",
            ".runners | length",
        ])?;
        if count.trim().parse::<u32>().unwrap_or(0) < 100 {
            break;
        }
    }
    Ok(Deleted::Gone)
}

/// The names of the runners GitHub has for a repository (owner/repo) or an organization.
fn runner_names_on_github(target: &str) -> Result<BTreeSet<String>, String> {
    let base = if target.contains('/') {
        format!("repos/{target}")
    } else {
        format!("orgs/{target}")
    };
    let mut names = BTreeSet::new();
    for page in 1..=10 {
        let got = gh_out(&[
            "api",
            &format!("{base}/actions/runners?per_page=100&page={page}"),
            "--jq",
            ".runners[].name",
        ])?;
        let n = got.lines().filter(|l| !l.trim().is_empty()).count();
        names.extend(got.lines().map(|l| l.trim().to_ascii_lowercase()));
        if n < 100 {
            break;
        }
    }
    names.remove("");
    Ok(names)
}

/// The host's runners for the repositories the declaration gives it that GitHub no longer has
/// (by name; names are compared as GitHub does, case ignored). `seen` keeps what GitHub said of
/// each repository, for the other hosts. A repository whose runners could not be read is said
/// in `unknown` and none of its runners is taken as gone.
fn gone_on_github(
    fleet: &Fleet,
    h: &HostSpec,
    st: &HostState,
    seen: &mut BTreeMap<String, Result<BTreeSet<String>, String>>,
    unknown: &mut Vec<String>,
) -> BTreeSet<String> {
    let mut gone = BTreeSet::new();
    for rec in &st.records {
        if rec.runner_name.is_empty() {
            continue;
        }
        let Some(repo) = repo_of_url(&rec.url) else {
            continue;
        };
        if !fleet
            .repos
            .iter()
            .any(|r| r.hosts.contains(&h.name) && r.full.eq_ignore_ascii_case(&repo))
        {
            continue;
        }
        let key = repo.to_ascii_lowercase();
        let names = seen
            .entry(key)
            .or_insert_with(|| runner_names_on_github(&repo));
        match names {
            Ok(n) if !n.contains(&rec.runner_name.to_ascii_lowercase()) => {
                gone.insert(rec.name.clone());
            }
            Ok(_) => {}
            Err(e) => {
                let line = format!(
                    "could not ask GitHub which runners {repo} has ({e}); whether its runners are still registered was not checked"
                );
                if !unknown.contains(&line) {
                    unknown.push(line);
                }
            }
        }
    }
    gone
}

/// The exit of the remote command when `host install` did not install the build.
const INSTALL_FAILED: i32 = 90;

/// Upload one host's job (and a token file per step that needs one) and start it.
/// What a sync made on a host, for its last line: "0.21.0-DEV.42 (abc1234), as declared (3
/// changes made)". The version is the one the host reports now (as planned when it cannot be
/// read).
/// What a sync made of a host: its version as it runs now, and whether that is the build the
/// plan installs. A host still on its old build after an update step is not as declared,
/// whatever the host said: a drain that ran past its wait, a stopped update, a step that failed.
fn made(l: &Live, n: usize) -> (Outcome, String) {
    let says = Captured::ssh(&l.spec.name, "runyard --version")
        .and_then(|c| c.output())
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|v| v.starts_with("runyard "));
    let n = count(n, "change", "changes");
    let update = l.plan.steps.iter().find_map(|x| match x {
        Step::Update { to, name, .. } => Some((to, name)),
        _ => None,
    });
    match (update, says) {
        (Some((to, name)), Some(v)) if !runs(&v, to) => (
            Outcome::Failed,
            format!(
                "still {}: {name} was not switched in (runyard sync --host {} --watch says why)",
                crate::builds::version_name(&v),
                l.spec.name
            ),
        ),
        (Some((_, name)), None) => (
            Outcome::Failed,
            format!(
                "its version could not be read after the update to {name}; runyard doctor --host {}",
                l.spec.name
            ),
        ),
        (_, Some(v)) => (
            Outcome::Done,
            format!(
                "{}, as declared ({n} made)",
                crate::builds::version_name(&v)
            ),
        ),
        (None, None) => (Outcome::Done, format!("as declared ({n} made)")),
    }
}

/// Does `runyard --version` (as `says`) name the build `b`?
fn runs(says: &str, b: &Build) -> bool {
    match b {
        Build::Release(t) => says
            .trim()
            .strip_prefix("runyard ")
            .and_then(|r| r.split_whitespace().next())
            .is_some_and(|v| v == t.trim_start_matches('v')),
        Build::Dev(c) => crate::builds::is_dev_of(says, c),
    }
}

/// The builds this sync sends to hosts, each downloaded and checked once.
#[derive(Default)]
struct Builds(Vec<(Build, Result<crate::builds::Fetched, String>)>);

impl Builds {
    fn get(&self, b: &Build) -> Result<&crate::builds::Fetched, String> {
        match self.0.iter().find(|(x, _)| x == b) {
            Some((_, Ok(f))) => Ok(f),
            Some((_, Err(e))) => Err(e.clone()),
            None => Err("internal: the build was not downloaded".into()),
        }
    }
}

/// All a host needs before its sync can start, which asks for the sudo password. The files on
/// the host are deleted when this is dropped.
struct Ready {
    _files: Vec<TokenFile>,
    /// Keeps the files there until then. After `_files`: they are deleted first.
    _held: Option<crate::run::Held>,
    /// The job's file on the host. `sync-start` deletes it first of all, so while it is there,
    /// sudo has not run it.
    job: String,
    how: How,
    /// The build that was copied to it, by name.
    copied: Option<String>,
    /// A step is left to follow after the start.
    rest: bool,
}

/// How a sync is started on a host.
enum How {
    /// With this command, under one sudo.
    Command(String),
    /// By bootstrap, which brings a host of before `host install` to this build first.
    Bootstrap(Build),
}

/// How a start on a host ended.
enum Start {
    /// It runs; follow it.
    Follow,
    /// Nothing is left to follow: an update alone, by bootstrap, which showed its output.
    Finished,
}

/// What a host that is made ready says of it, for the person who waits.
enum Doing {
    Now(String),
    Ready,
    /// Its result says why.
    Failed,
}

/// "5.2 MiB".
fn mebibytes(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10).div_ceil(1 << 20);
    format!("{}.{} MiB", tenths / 10, tenths % 10)
}

/// Make every host of `todo` ready at the same time, in its order: tokens from GitHub, the build
/// and the job, all without sudo. Ctrl-C ends it, and what was put on the hosts is deleted.
fn make_ready(
    fleet: &Fleet,
    todo: &[(&Live, Vec<String>)],
    wait_timeout: u64,
    rp: &mut Report,
) -> Vec<Result<Ready, String>> {
    use crate::builds::CtrlC;
    rp.heading("prepare", None);
    if todo.len() > 1 {
        rp.aside(&format!(
            "{} at the same time, then their syncs start",
            count(todo.len(), "host", "hosts")
        ));
    }
    rp.flush();
    let _guard = CtrlC::catch();
    let mut builds = Builds::default();
    for (l, _) in todo.iter().filter(|(l, _)| l.state.can_install) {
        for s in &l.plan.steps {
            if let Step::Update { to, name, .. } = s
                && !builds.0.iter().any(|(b, _)| b == to)
            {
                rp.aside(&format!("getting {name} from GitHub and checking it"));
                rp.flush();
                let got = remote::fetch_for_hosts(to).map(|(f, checks)| {
                    for c in checks {
                        rp.detail(&c);
                    }
                    f
                });
                builds.0.push((to.clone(), got));
            }
        }
    }
    rp.flush();
    let builds = &builds;
    let mut ready: Vec<Result<Ready, String>> = std::thread::scope(|s| {
        let (tell, told) = std::sync::mpsc::channel::<(&str, Doing)>();
        let made: Vec<_> = todo
            .iter()
            .map(|(l, forget)| {
                let tell = tell.clone();
                s.spawn(move || {
                    let host = l.spec.name.as_str();
                    let say = |d: Doing| {
                        let _ = tell.send((host, d));
                    };
                    let r = make_host_ready(fleet, l, forget, wait_timeout, builds, &say);
                    say(if r.is_ok() {
                        Doing::Ready
                    } else {
                        Doing::Failed
                    });
                    r
                })
            })
            .collect();
        drop(tell);
        // each line as it comes, until every host has said its last
        for (host, doing) in told {
            match doing {
                Doing::Now(what) => rp.aside(&format!("{host}: {what}")),
                Doing::Ready => rp.ok(&format!("{host}: ready")),
                Doing::Failed => rp.warn(&format!("{host}: not ready (why: see its result below)")),
            }
            rp.flush();
        }
        made.into_iter()
            .map(|t| {
                t.join()
                    .unwrap_or_else(|_| Err("internal error while preparing it".into()))
            })
            .collect()
    });
    if CtrlC::caught() {
        for r in &mut ready {
            *r = Err(
                "stopped (Ctrl-C) before its sync was started; nothing was changed there".into(),
            );
        }
    }
    ready
}

/// Rings the terminal's bell: an answer is needed.
fn bell(rp: &mut Report) {
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        rp.raw(b"\x07");
    }
}

fn make_host_ready(
    fleet: &Fleet,
    l: &Live,
    forget: &[String],
    wait_timeout: u64,
    builds: &Builds,
    say: &dyn Fn(Doing),
) -> Result<Ready, String> {
    use crate::host::sync_job::{Job, JobStep};
    let host = &l.spec.name;
    let tokens: usize = l
        .plan
        .steps
        .iter()
        .map(|s| match s {
            Step::Add { .. } | Step::Switch { .. } | Step::Reregister { .. } => 2,
            Step::Remove { repo: Some(_), .. } => 1,
            _ => 0,
        })
        .sum();
    if tokens > 0 {
        say(Doing::Now(format!(
            "{} from GitHub",
            count(tokens, "token", "tokens")
        )));
    }
    // without it the files go some seconds after the last upload, which may be long before the
    // other hosts are ready; a start then says that its job is gone
    let held = crate::run::Held::on(host).ok();
    let mut files: Vec<TokenFile> = vec![];
    let mut steps: Vec<JobStep> = forget
        .iter()
        .map(|i| JobStep::Forget {
            instance: i.clone(),
        })
        .collect();
    let mut update: Option<(&Build, &String, bool)> = None;
    for s in &l.plan.steps {
        match s {
            Step::Config { key, to, .. } => steps.push(JobStep::Config {
                key: key.to_string(),
                value: to.clone(),
            }),
            Step::Badges { to, .. } => steps.push(JobStep::Unbadged {
                repos: to.iter().cloned().collect(),
            }),
            Step::Add {
                repo, base, count, ..
            }
            | Step::Switch {
                repo, base, count, ..
            }
            | Step::Reregister {
                repo, base, count, ..
            } => {
                let reregister = match s {
                    Step::Reregister { members, .. } => members.clone(),
                    _ => vec![],
                };
                let spec = fleet
                    .repos
                    .iter()
                    .find(|r| &r.full == repo)
                    .ok_or("internal: repository not in the plan")?;
                let a = remote::token_file(host, &spec.target, Kind::Registration)?;
                let b = remote::token_file(host, &spec.target, Kind::Removal)?;
                steps.push(JobStep::Add {
                    repo: repo.clone(),
                    instance: base.clone(),
                    count: *count,
                    labels: spec.labels.clone(),
                    token: a.path().to_string(),
                    removal_token: b.path().to_string(),
                    reregister,
                });
                files.extend([a, b]);
            }
            Step::Remove {
                instance,
                repo,
                after_add,
                ..
            } => {
                let token = match repo {
                    Some(r) => {
                        let f = remote::token_file(host, &target_of(r)?, Kind::Removal)?;
                        let p = f.path().to_string();
                        files.push(f);
                        Some(p)
                    }
                    None => None,
                };
                steps.push(JobStep::Remove {
                    instance: instance.clone(),
                    token,
                    after_add: after_add.clone(),
                });
            }
            Step::Update { to, name, down, .. } => update = Some((to, name, *down)),
        }
    }
    // The build is checked here and sent; the host checks it again and installs it with
    // `host install` (the version in use watches the new one and takes it back if it fails).
    let mut install = String::new();
    // a host whose sync can install it starts at once and drains in its own time: the next
    // host's sudo password is asked now, not after this host's running jobs have ended
    let mut in_job = String::new();
    let mut copied = None;
    if let Some((to, name, down)) = update.filter(|_| l.state.can_install) {
        let f = builds
            .get(to)
            .map_err(|e| format!("{e}; nothing was changed on {host}"))?;
        let size = std::fs::metadata(f.dir.join(&f.archive))
            .map(|m| format!(" ({})", mebibytes(m.len())))
            .unwrap_or_default();
        say(Doing::Now(format!("copying {name}{size}")));
        remote::copy_to_host(host, f)?;
        copied = Some(name.clone());
        if l.state.sync_install {
            in_job = format!(
                " --install {} --from \"$HOME/.runyard-incoming\"{}",
                sh_quote(&to.token()),
                if down { " --allow-older" } else { "" }
            );
        } else {
            install = format!(
                "runyard host install {} --from '$HOME/.runyard-incoming' --detach{}{} || exit {INSTALL_FAILED}; ",
                sh_quote(&to.token()),
                if down { " --allow-older" } else { "" },
                if l.state.install_events {
                    " --events"
                } else {
                    ""
                }
            );
        }
    }
    let rest = !steps.is_empty() || !in_job.is_empty();
    let job = Job {
        steps,
        wait_timeout,
        received: 0,
        // a host updated in this sync is newer still; one of before gets text
        events: l.state.events,
        install: None,
    };
    let text = serde_json::to_string(&job).map_err(|e| e.to_string())?;
    let path = remote::upload_private(host, &text)?;
    files.push(TokenFile::new(host, path.clone()));
    let how = if let Some((to, _, _)) = update.filter(|_| !l.state.can_install) {
        How::Bootstrap(to.clone())
    } else {
        let start = format!(
            "{} host sync-start {} --no-follow{in_job}",
            l.state.program(),
            sh_quote(&path)
        );
        // One sudo for both, so the password is asked once.
        How::Command(if install.is_empty() {
            format!("sudo {start}")
        } else {
            format!("sudo sh -c \"{install}{start}\"")
        })
    };
    Ok(Ready {
        _files: files,
        _held: held,
        job: path,
        how,
        copied,
        rest,
    })
}

/// How sudo is used on a host.
enum Sudo {
    /// It asks for no password there.
    Free,
    /// With this password, which it took.
    Password(crate::run::Secret),
    /// It took none, and the person gave up.
    GivenUp,
}

impl Sudo {
    fn password(&self) -> Option<&crate::run::Secret> {
        match self {
            Sudo::Password(p) => Some(p),
            _ => None,
        }
    }
}

/// The start of its sync returns at once, with little to show: it can run with its output read.
fn starts_at_once(s: &HostState) -> bool {
    s.sync_install && s.events
}

/// Ask for the sudo passwords before anything is made ready: for each of `hosts` whose sudo wants
/// one, one host after another. Each is tried at once, so that a mistake is corrected on the spot
/// and nobody has to be there later, and only on the host it was typed for. Without a terminal
/// nothing is asked, and each start is left to its own sudo.
fn ask_passwords(hosts: Vec<&str>, rp: &mut Report) -> Result<BTreeMap<String, Sudo>, String> {
    use crate::run::Secret;
    use std::io::IsTerminal;
    let mut known = BTreeMap::new();
    if hosts.is_empty() || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(known);
    }
    let takes = |host: &str, p: Option<&Secret>| -> Result<(), String> {
        let o = Captured::sudo(host, "true", p)?;
        match o.status.code() {
            Some(0) => Ok(()),
            // ssh's own failure says nothing about the password
            Some(255) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            _ => Err(String::new()),
        }
    };
    // which ask at all: no password is sent here, so all hosts at the same time
    let free: Vec<bool> = std::thread::scope(|s| {
        let each: Vec<_> = hosts
            .iter()
            .map(|h| s.spawn(move || takes(h, None).is_ok()))
            .collect();
        each.into_iter()
            .map(|t| t.join().unwrap_or(false))
            .collect()
    });
    let mut left = vec![];
    for (h, free) in hosts.into_iter().zip(free) {
        if free {
            known.insert(h.to_string(), Sudo::Free);
        } else {
            left.push(h);
        }
    }
    let ask = |rp: &mut Report, what: &str| -> Result<Option<Secret>, String> {
        rp.flush();
        bell(rp);
        crate::ui::discard_typed_ahead();
        let p = rpassword::prompt_password(what)
            .map(Secret::new)
            .map_err(|e| format!("cannot read the password: {e}"))?;
        Ok((!p.is_empty()).then_some(p))
    };
    if left.len() > 1 {
        rp.aside(&format!(
            "{} hosts ask for a sudo password: {}",
            left.len(),
            left.join(", ")
        ));
    }
    for h in left {
        let again = format!("sudo password for {h} (Enter alone: leave this host out): ");
        let mut typed = ask(rp, &format!("sudo password for {h} (not stored): "))?;
        if typed.is_none() {
            rp.warn(&format!(
                "that was empty: type the password, or Enter alone once more to leave {h} out"
            ));
            typed = ask(rp, &again)?;
        }
        let mut more = 3;
        let sudo = loop {
            let Some(p) = typed else { break Sudo::GivenUp };
            let Err(why) = takes(h, Some(&p)) else {
                break Sudo::Password(p);
            };
            let why = if why.is_empty() {
                "sudo did not take it"
            } else {
                &why
            };
            rp.warn(&format!("{h}: {why}"));
            if more == 0 {
                break Sudo::GivenUp;
            }
            more -= 1;
            typed = ask(rp, &again)?;
        };
        known.insert(h.to_string(), sudo);
    }
    Ok(known)
}

/// What the start on a host answered, and whether its job is still there (sudo did not run it).
type Said = Result<(std::process::Output, bool), String>;

/// Start the syncs of the hosts whose password is known, all at the same time. None: that host's
/// is started on its own, by `start_host`.
fn start_with_passwords(
    todo: &[(&Live, Vec<String>)],
    ready: &[Result<Ready, String>],
    sudo: &BTreeMap<String, Sudo>,
) -> Vec<Option<Said>> {
    std::thread::scope(|s| {
        let each: Vec<_> = todo
            .iter()
            .zip(ready)
            .map(|((l, _), ready)| {
                let host = l.spec.name.as_str();
                let sudo = sudo.get(host)?;
                let ready = ready.as_ref().ok()?;
                let How::Command(cmd) = &ready.how else {
                    return None;
                };
                let cmd = cmd.strip_prefix("sudo ")?;
                Some(s.spawn(move || {
                    let o = Captured::sudo(host, cmd, sudo.password())?;
                    let there = !o.status.success() && job_is_there(host, &ready.job);
                    Ok((o, there))
                }))
            })
            .collect();
        each.into_iter()
            .map(|t| t.map(|t| t.join().unwrap_or_else(|_| Err("internal error".into()))))
            .collect()
    })
}

/// Lay out what the start on a host said.
fn started_with_password(ready: Ready, said: Said, rp: &mut Report) -> Result<Start, String> {
    if let Some(name) = &ready.copied {
        rp.ok(&remote::copied(name));
    }
    let (o, there) = said?;
    if o.status.success() {
        return Ok(if ready.rest {
            Start::Follow
        } else {
            Start::Finished
        });
    }
    let why = [&o.stdout, &o.stderr]
        .iter()
        .flat_map(|t| {
            String::from_utf8_lossy(t)
                .lines()
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(if there {
        format!("sudo did not let the sync start there ({why}); nothing was changed")
    } else {
        format!("the sync could not be started there ({why}); nothing was changed")
    })
}

/// The job's file is still on the host: `sync-start`, which deletes it before anything else,
/// did not run. No answer counts as not there, so nothing is started twice.
fn job_is_there(host: &str, job: &str) -> bool {
    Captured::ssh(host, &format!("test -f {}", sh_quote(job))).is_ok_and(|c| c.succeeds())
}

/// Start the sync on one host that was made ready.
fn start_host(l: &Live, ready: Ready, rp: &mut Report) -> Result<Start, String> {
    let host = &l.spec.name;
    let ended = if ready.rest {
        Start::Follow
    } else {
        Start::Finished
    };
    let cmd = match &ready.how {
        How::Command(c) => c,
        How::Bootstrap(to) => {
            // A host before `host install` is updated the way it was (bootstrap); the rest of
            // the sync runs right after it under the same sudo (the updated program starts it).
            bell(rp);
            let code = remote::prepare(
                host,
                &remote::Prepare {
                    title: "update",
                    repo_url: format!("https://github.com/{}.git", crate::builds::repo()),
                    verbose: false,
                    force: false,
                    drain_timeout: None,
                    skip_if_current: true,
                    build: to.clone(),
                    then: Some(format!(
                        "runyard host sync-start {} --no-follow",
                        sh_quote(&ready.job)
                    )),
                },
            )?;
            return match code {
                0 => Ok(ended),
                INSTALL_FAILED => Err(format!(
                    "the update of {host} failed (see above); nothing else was changed there"
                )),
                _ => Err("the sync could not be started there (see above)".into()),
            };
        }
    };
    if let Some(name) = &ready.copied {
        rp.ok(&remote::copied(name));
    }
    rp.flush();
    bell(rp);
    // laid out here when the host says it as events; a sudo prompt comes through as it is
    let status = if l.state.events && (!cmd.contains(" host install ") || l.state.install_events) {
        let mut relay = crate::report::Relay::over_ssh();
        let st = Interactive::ssh(host, cmd).each_piece(|b| relay.feed(rp, b))?;
        relay.end(rp);
        st
    } else {
        Interactive::ssh(host, cmd).status()?
    };
    match status.code() {
        // `host install --detach` showed the install and the update to their end
        Some(0) => Ok(ended),
        Some(INSTALL_FAILED) => Err(format!(
            "runyard was not installed on {host} (see above); nothing else was changed there"
        )),
        _ if job_is_there(host, &ready.job) => {
            Err("sudo did not let the sync start there (see above); nothing was changed".into())
        }
        _ => Err("the sync could not be started there (see above); nothing was changed".into()),
    }
}

/// Show the sync that runs on `host` to its end: its events laid out here, as this machine's own
/// (a host of before writes text, shown as it is). Closing the view (Ctrl-C) leaves it running.
fn follow_sync(
    host: &str,
    s: &HostState,
    rp: &mut Report,
) -> Result<std::process::ExitStatus, String> {
    if !s.events {
        let cmd = format!("{} host sync-follow", s.program());
        return Interactive::ssh(host, &cmd).status();
    }
    let cmd = format!("{} host sync-follow --events", s.program());
    let mut relay = crate::report::Relay::over_ssh();
    let st = Interactive::ssh(host, &cmd).each_piece(|b| relay.feed(rp, b))?;
    relay.end(rp);
    Ok(st)
}

/// Jobs on the host reach addresses past its router that `deny-networks` does not cover: who
/// holds them (RDAP, asked from here) and the line that would keep jobs off them. Only a
/// suggestion: the site's network may hold what jobs need, so a person decides.
fn past_the_router(rp: &mut Report, h: &HostSpec, s: &HostState, ask_rdap: bool) {
    let declared = h
        .config
        .iter()
        .find(|(k, _)| k.name == "deny-networks")
        .and_then(|(_, v)| crate::host::master::network::parse_deny(v).ok())
        .unwrap_or_default();
    let Some(first) = s
        .beyond
        .iter()
        .find(|ip| !declared.iter().any(|d| d.net.contains(**ip)))
    else {
        return;
    };
    let file = format!("[hosts.{}.config] (or [defaults.config])", h.name);
    if !ask_rdap {
        rp.note(
            &h.name,
            &format!(
                "its jobs reach {first} past its router; who holds it was not looked up (--no-rdap). If it is your site's network, declare its range with deny-networks in {file}"
            ),
            None,
        );
        return;
    }
    match crate::cli::rdap::lookup(*first) {
        Ok(b) => {
            let nets: Vec<String> = b.nets.iter().map(|n| n.to_string()).collect();
            let line = std::iter::once(String::new())
                .chain(declared.iter().map(|d| format!("{}:{}", d.net, d.reason)))
                .chain(nets.iter().map(|n| format!("{n}:site-network")))
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            rp.note(
                &h.name,
                &format!(
                    "its jobs reach {first} past its router, in {} held by {} (RDAP, through rdap.org). If that is your site's network, keep jobs off it with this line in {file}:",
                    nets.join(" "),
                    b.holder
                ),
                Some(&format!("deny-networks = \"{line}\"")),
            );
        }
        Err(e) => rp.note(
            &h.name,
            &format!(
                "its jobs reach {first} past its router; who holds it could not be looked up ({e}). If it is your site's network, declare its range with deny-networks in {file}"
            ),
            None,
        ),
    }
}

fn print_host(rp: &mut Report, h: &HostSpec, s: &HostState, p: &HostPlan) {
    rp.heading(
        &h.name,
        Some(
            &s.version
                .as_deref()
                .map(crate::builds::version_name)
                .unwrap_or_else(|| "no runyard installed".into()),
        ),
    );
    if let Some(r) = &s.sync_running {
        rp.warn(&format!("a sync is running: {r}"));
    }
    // What differs from runyard's defaults, every time: nothing changes behavior unseen.
    rp.emit(Event::Settings {
        settings: h
            .config
            .iter()
            .filter(|(k, v)| v != k.default)
            .map(|(k, v)| Setting {
                key: k.name.into(),
                value: v.clone(),
                default: k.default.into(),
                origin: h
                    .from
                    .get(k.name)
                    .cloned()
                    .unwrap_or_else(|| "the file".into()),
            })
            .collect(),
    });
    for (r, n, _) in &p.in_sync {
        rp.same(Same::Runners {
            repo: r.clone(),
            count: *n,
        });
    }
    for s in &p.steps {
        let (verb, text) = describe_parts(s);
        rp.plan(&verb, &text);
    }
    for n in &p.notes {
        rp.aside(n);
    }
    if p.steps.is_empty() && p.in_sync.is_empty() {
        rp.aside("no runners, none declared");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hosts_with_one_machine_name_are_found() {
        let st = |m: &str| {
            parse_state(&format!(
                "RUNYARD-VERSION runyard 0.22.0\nRUNYARD-MACHINE {m}\n"
            ))
        };
        let (a, b, c) = (st("node-a"), st("Node-A.lab.example"), st("node-b"));
        assert_eq!(a.machine.as_deref(), Some("node-a"));
        assert_eq!(
            same_machine_names([("a", &a), ("b", &b), ("c", &c)].into_iter()),
            vec!["a and b have the same machine name 'node-a': their runners would be named alike on GitHub and take each other's registrations".to_string()]
        );
        assert!(same_machine_names([("a", &a), ("c", &c)].into_iter()).is_empty());
        // a host that does not say its name is not compared
        let old = parse_state("RUNYARD-VERSION runyard 0.22.0\n");
        assert_eq!(old.machine, None);
        assert!(same_machine_names([("a", &a), ("o", &old)].into_iter()).is_empty());
    }

    #[test]
    fn hosts_copied_from_one_disk_are_found() {
        let st = |id: &str| {
            parse_state(&format!(
                "RUNYARD-VERSION runyard 0.22.0\nRUNYARD-MACHINE m\nRUNYARD-MACHINE-ID {id}\n"
            ))
        };
        let (a, b, c) = (
            st("0123456789abcdef0123456789abcdef"),
            st("0123456789ABCDEF0123456789abcdef"),
            st("fedcba9876543210fedcba9876543210"),
        );
        assert_eq!(a.machine.as_deref(), Some("m"));
        let found = same_machine_ids([("a", &a), ("b", &b), ("c", &c)].into_iter());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("a and b have the same /etc/machine-id"));
        assert!(same_machine_ids([("a", &a), ("c", &c)].into_iter()).is_empty());
        // no id, or something that is none (an older host, an empty file): not compared
        let (none, bad) = (st(""), st("uninitialized"));
        assert!(none.machine_id.is_none() && bad.machine_id.is_none());
        assert!(same_machine_ids([("n", &none), ("x", &bad)].into_iter()).is_empty());
    }

    #[test]
    fn a_machine_named_otherwise_than_declared_is_said() {
        let st =
            parse_state("RUNYARD-VERSION runyard 0.22.0\nRUNYARD-MACHINE node-a.lab.example\n");
        for same in [
            "node-a",
            "Node-A",
            "ops@node-a",
            "ops@node-a.lab.example",
            "192.0.2.7",
            "ops@192.0.2.7",
            "::1",
        ] {
            assert_eq!(other_machine_name(same, &st), None, "{same}");
        }
        assert_eq!(other_machine_name("node-b", &st), Some("node-a"));
        assert_eq!(other_machine_name("ops@node-b", &st), Some("node-a"));
        let old = parse_state("RUNYARD-VERSION runyard 0.22.0\n");
        assert_eq!(other_machine_name("node-b", &old), None);
    }

    use super::*;

    #[test]
    fn rdap_is_asked_unless_the_flag_or_the_variable_says_not() {
        assert!(!rdap_off_by(false, None));
        assert!(!rdap_off_by(false, Some("")));
        assert!(!rdap_off_by(false, Some("0")));
        assert!(rdap_off_by(true, None));
        assert!(rdap_off_by(false, Some("1")));
        assert!(rdap_off_by(false, Some("yes")));
    }

    /// The release of version v, as the latest of the channel.
    fn rel(v: (u64, u64, u64)) -> Wanted {
        Wanted::release(&format!("v{}.{}.{}", v.0, v.1, v.2), false).unwrap()
    }

    const FILE: &str = r#"
[hosts.host-a]
config = { max-concurrent-jobs = 3, min-free-gib = 20 }
serve = ["acme/BetaRun-dev", "acme/paper-2026"]

[hosts.host-b]
config = { max-concurrent-jobs = 1 }
serve = ["acme/paper-2026"]

[repos."acme/paper-2026"]
runs-on = false
"#;

    /// A declaration read and expanded, with no owner looked through.
    fn fleet(text: &str) -> Fleet {
        let mut f = parse(text).unwrap();
        f.expand(&BTreeMap::new(), &BTreeSet::new()).unwrap();
        f
    }

    fn state(records: &[(&str, &str)], conf: &str) -> HostState {
        HostState {
            version: Some("runyard 0.20.0 (abcdef1)".into()),
            records: records
                .iter()
                .map(|(n, r)| Record {
                    name: n.to_string(),
                    url: format!("https://github.com/{r}"),
                    runner_name: format!("m-{}", n.rsplit('.').next().unwrap_or("")),
                    direct: true,
                })
                .collect(),
            conf: Conf::parse(conf),
            ..Default::default()
        }
    }

    #[test]
    fn jobs_warn_where_the_readme_lacks_the_keep_private_badge() {
        let mut f = fleet(FILE);
        let a = &f.hosts[0];
        let mut st = state(&[], "");
        // a host whose runyard does not know the warning gets no step
        let p = plan_host(&f, a, &st, None);
        assert!(!p.steps.iter().any(|s| matches!(s, Step::Badges { .. })));
        st.unbadged = Some(BTreeSet::new());
        f.badges.insert("acme/betarun-dev".into(), false);
        f.badges.insert("acme/paper-2026".into(), true);
        let p = plan_host(&f, a, &st, None);
        let to = p.steps.iter().find_map(|s| match s {
            Step::Badges { to, .. } => Some(to.clone()),
            _ => None,
        });
        assert_eq!(to, Some(["acme/betarun-dev".to_string()].into()));
        // a README that could not be read keeps what the host has
        st.unbadged = Some(["acme/betarun-dev".to_string()].into());
        f.badges.clear();
        let p = plan_host(&f, a, &st, None);
        assert!(!p.steps.iter().any(|s| matches!(s, Step::Badges { .. })));
        // and a repository no longer served leaves the list
        st.unbadged = Some(["acme/gone".to_string()].into());
        let p = plan_host(&f, a, &st, None);
        assert!(
            p.steps
                .iter()
                .any(|s| matches!(s, Step::Badges { to, .. } if to.is_empty()))
        );
    }

    #[test]
    fn the_host_state_tells_what_it_served_and_which_jobs_warn() {
        let st = parse_state(
            "RUNYARD-VERSION runyard 0.22.0\nRUNYARD-SERVED Acme/Old acme/x\nRUNYARD-UNBADGED acme/x\nRUNYARD-CONF\n",
        );
        assert_eq!(
            st.served,
            ["acme/old".to_string(), "acme/x".to_string()].into()
        );
        assert_eq!(st.unbadged, Some(["acme/x".to_string()].into()));
        assert_eq!(
            parse_state("RUNYARD-VERSION runyard 0.21.0\n").unbadged,
            None
        );
    }

    #[test]
    fn parses_and_checks() {
        let f = fleet(FILE);
        assert_eq!(f.hosts.len(), 2);
        assert_eq!(f.repos[0].base, "acme.BetaRun-dev");
        assert!(f.warnings.is_empty(), "{:?}", f.warnings);
        assert_eq!(f.repos[0].hosts, vec!["host-a"]);
        assert_eq!(f.repos[1].hosts, vec!["host-a", "host-b"]);
        assert!(!f.repos[1].runs_on);
        // the two it declares, and its share of GitHub's limit
        assert_eq!(f.hosts[0].config.len(), 3);
        for (bad, why) in [
            ("[repos.\"acme/x\"]\n", "no [hosts"),
            ("[hosts.a]\n[repos.acme]\n", "give <owner>/<repo>"),
            (
                "[hosts.a]\n[repos.\"acme/x\"]\n[repos.\"ACME/X\"]\n",
                "twice",
            ),
            (
                "[hosts.a]\n[repos.\"acme/x\"]\nlabels = \"a b\"\n",
                "comma-separated",
            ),
            (
                "[hosts.a]\nconfig = { max-concurrent-jobs = 99 }\n",
                "between",
            ),
            ("[hosts.a]\nconfig = { nope = 1 }\n", "unknown setting"),
            (
                "[hosts.a]\n[repos.\"acme/x\"]\ncolour = 1\n",
                "unknown field",
            ),
            ("[hosts.\"-x\"]\n", "invalid host"),
        ] {
            let e = parse(bad).err().unwrap_or_default();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }

    #[test]
    fn serve_names_repositories_and_owners_per_host() {
        use crate::cli::discover::Found;
        let text = r#"
exclude = ["acme/skip"]
[defaults]
serve = ["acme"]
[hosts.host-a]
[hosts.host-b]
serve = ["acme", "beta/tool"]
[hosts.host-c]
serve = ["beta/tool", "acme/pinned"]
[repos."acme/paper"]
labels = "gpu"
[repos."other/old"]
runs-on = false
"#;
        let mut f = parse(text).unwrap();
        assert_eq!(f.owners(), ["acme".to_string()].into_iter().collect());
        assert_eq!(f.hosts[0].serve, vec![Serve::Owner("acme".into())]);
        let mut found = BTreeMap::new();
        found.insert(
            "acme".to_string(),
            ["acme/paper", "acme/new", "acme/skip"]
                .iter()
                .map(|r| Found {
                    full: r.to_string(),
                    why: "ci.yml".into(),
                    id: 1,
                })
                .collect::<Vec<_>>(),
        );
        f.expand(&found, &BTreeSet::new()).unwrap();
        let hosts = |r: &str| {
            f.repos
                .iter()
                .find(|x| x.full == r)
                .map(|x| x.hosts.clone())
                .unwrap_or_default()
        };
        let spec = |r: &str| f.repos.iter().find(|x| x.full == r).unwrap();
        // [repos] gives settings to a repository where it is served
        assert_eq!(hosts("acme/paper"), vec!["host-a", "host-b"]);
        assert_eq!(spec("acme/paper").labels.as_deref(), Some("gpu"));
        assert!(spec("acme/new").labels.is_none() && spec("acme/new").runs_on);
        assert_eq!(hosts("acme/pinned"), vec!["host-c"]);
        // settings of a repository that nothing serves: said, and nothing else
        assert!(f.repos.iter().all(|r| r.full != "other/old"));
        assert_eq!(
            f.warnings,
            vec!["[repos.\"other/old\"]: no host serves it, so its settings do nothing"]
        );
        assert_eq!(hosts("acme/new"), vec!["host-a", "host-b"]);
        assert_eq!(hosts("beta/tool"), vec!["host-b", "host-c"]);
        assert!(f.repos.iter().all(|r| r.full != "acme/skip"));
        for (bad, why) in [
            ("[hosts.a]\nserve = [\"a/b/c\"]\n", "not <owner>/<repo>"),
            ("[hosts.a]\nserve = [\"bad--owner\"]\n", "neither"),
            ("[hosts.a]\nserve = [\"acme\", \"ACME\"]\n", "twice"),
            ("exclude = [\"acme\"]\n[hosts.a]\n", "exclude"),
            (
                "exclude = [\"acme/x\"]\n[hosts.a]\nserve = [\"acme/x\"]\n",
                "both declared and excluded",
            ),
        ] {
            let e = parse(bad).err().unwrap_or_default();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }

    #[test]
    fn a_setting_runyard_no_longer_has_stops_sync_with_the_line_to_delete() {
        // quietly ignored, it would leave the file saying what does not happen
        let e = parse(
            "[defaults]\nconfig = { max-concurrent-jobs = 2, pause-when-full = true, slot-wait-seconds = 60 }\n[hosts.a]\n",
        )
        .err()
        .unwrap_or_default();
        assert!(
            e.contains("line 2: `pause-when-full` is retired in 0.19") && e.contains("delete it"),
            "{e}"
        );
        assert!(
            e.contains("line 2: `slot-wait-seconds` is retired in 0.19"),
            "{e}"
        );
        let e = parse(
            "[hosts.a]\n\n[[repo]]\nname = \"acme/x\"\ncount = 3\n\n[[repo]]\nname = \"acme/y\"\nhosts = [\"a\"]\nlabels = \"gpu\"\nruns-on = false\n",
        )
        .err()
        .unwrap_or_default();
        assert_eq!(
            e,
            "lines 3, 7: [[repo]] was removed in 0.22: a host's serve names its repositories. In place of these tables, write:\n  \
             [defaults] serve = [\"acme/x\"]\n  \
             [hosts.a] serve = [\"acme/y\"]\n  \
             [repos.\"acme/y\"] labels = \"gpu\", runs-on = false\n  \
             (a host with a serve of its own does not take [defaults] serve: add them there too)"
        );
        assert_eq!(
            lines_setting("labels = \"a\"\nconfig = { x = 1, labels=2 }\n", "labels"),
            vec![1, 2]
        );
        assert!(lines_setting("name = \"count = 3\"\n", "count").is_empty());
    }

    #[test]
    fn defaults_apply_to_every_host_and_a_host_overrides_them() {
        let f = parse(
            "[defaults]\nconfig = { max-concurrent-jobs = 2, min-free-gib = 30 }\n\
             [hosts.a]\nconfig = { max-concurrent-jobs = 4 }\n[hosts.b]\n",
        )
        .unwrap();
        let get = |h: usize, k: &str| {
            f.hosts[h]
                .config
                .iter()
                .find(|(x, _)| x.name == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get(0, "max-concurrent-jobs").as_deref(), Some("4"));
        assert_eq!(get(0, "min-free-gib").as_deref(), Some("30"));
        assert_eq!(get(1, "max-concurrent-jobs").as_deref(), Some("2"));
        assert_eq!(get(0, GITHUB_SHARE).as_deref(), Some("1/2"));
        assert_eq!(f.hosts[0].config.len(), 3);
        let e = parse("[defaults]\nconfig = { max-concurrent-jobs = 99 }\n[hosts.a]\n")
            .err()
            .unwrap();
        assert!(e.contains("[defaults.config]"), "{e}");
    }

    #[test]
    fn each_host_is_told_its_share_of_the_request_limit() {
        let share = |f: &Fleet, h: usize| {
            f.hosts[h]
                .config
                .iter()
                .find(|(k, _)| k.name == GITHUB_SHARE)
                .map(|(_, v)| v.clone())
        };
        let steps = |f: &Fleet, h: usize, state: &str| -> Vec<String> {
            plan_host(f, &f.hosts[h], &parse_state(state), None)
                .steps
                .iter()
                .map(describe)
                .collect()
        };
        let f = parse("[hosts.a]\n[hosts.b]\n[hosts.c]\n").unwrap();
        assert_eq!(share(&f, 0).as_deref(), Some("1/3"));
        assert_eq!(share(&f, 2).as_deref(), Some("3/3"));
        let new = "RUNYARD-VERSION runyard 0.24.0\nRUNYARD-GITHUB-SHARE\nRUNYARD-CONF\n";
        assert_eq!(steps(&f, 1, new), ["config  github-share: auto -> 2/3"]);
        // in place, nothing to do; another host in the file, and each is told the new number
        let told = format!("{new}RUNYARD_GITHUB_SHARE=2/3\n");
        assert!(steps(&f, 1, &told).is_empty());
        let g = parse("[hosts.a]\n[hosts.b]\n[hosts.c]\n[hosts.d]\n").unwrap();
        assert_eq!(steps(&g, 1, &told), ["config  github-share: 2/3 -> 2/4"]);
        // a host whose runyard does not know the setting: left out until it is updated
        let old = "RUNYARD-VERSION runyard 0.23.0\nRUNYARD-CONF\n";
        assert!(steps(&f, 1, old).is_empty());
        // one host has nobody to share with, and what the file says wins
        let one = parse("[hosts.a]\n").unwrap();
        assert_eq!(share(&one, 0), None);
        let own = parse("[hosts.a]\nconfig = { github-share = \"2/6\" }\n[hosts.b]\n").unwrap();
        assert_eq!(share(&own, 0).as_deref(), Some("2/6"));
        assert_eq!(share(&own, 1).as_deref(), Some("2/2"));
        let e = parse("[hosts.a]\nconfig = { github-share = \"7/6\" }\n")
            .err()
            .unwrap();
        assert!(e.contains("github-share must be auto or k/N"), "{e}");
    }

    #[test]
    fn a_setting_the_host_does_not_know_yet_is_left_to_the_next_sync_and_said() {
        let f = parse("[hosts.a]\n[hosts.b]\n").unwrap();
        let plan = |state: &str, want: Option<&Wanted>| {
            let p = plan_host(&f, &f.hosts[0], &parse_state(state), want);
            let steps: Vec<String> = p.steps.iter().map(describe).collect();
            let said = p.notes.iter().any(|n| {
                n.starts_with("github-share: ")
                    && n.ends_with("the next runyard sync sets it to 1/2")
            });
            (steps, said)
        };
        let up = Wanted::release("v0.24.0", false).unwrap();
        let pinned = Wanted::release("v0.23.1", true).unwrap();
        let old = "RUNYARD-VERSION runyard 0.23.0\nRUNYARD-INSTALL\n";
        let installs = format!("{old}RUNYARD-SYNC-INSTALL\nRUNYARD-CONF\n");
        // updated by this sync, whether or not its sync installs runyard itself: the update alone
        for state in [&installs, &format!("{old}RUNYARD-CONF\n")] {
            let (steps, said) = plan(state, Some(&up));
            assert!(said);
            assert_eq!(steps.len(), 1, "{steps:?}");
            assert!(steps[0].starts_with("update "), "{steps:?}");
        }
        // moved to a version that does not know it either, or not moved
        let (steps, said) = plan(&installs, Some(&pinned));
        assert!(said && !steps.iter().any(|s| s.contains("github-share")));
        assert_eq!(plan(&installs, None), (vec![], true));
        // the host after its update: the setting, and nothing more to say
        let new = "RUNYARD-VERSION runyard 0.24.0\nRUNYARD-GITHUB-SHARE\nRUNYARD-CONF\n";
        let set = vec!["config  github-share: auto -> 1/2".to_string()];
        assert_eq!(plan(new, Some(&up)), (set, false));
    }

    #[test]
    fn the_runners_of_a_repository_follow_the_automatic_number_of_jobs() {
        let auto = Conf::parse("RUNYARD_MAX_CONCURRENT_JOBS=auto\n");
        // a host that says its size: 20 GiB and 8 CPUs have room for 4 jobs
        let st =
            parse_state("RUNYARD-VERSION runyard 0.23.0\nRUNYARD-SIZE 20971520 8\nRUNYARD-CONF\n");
        assert_eq!(st.size, Some((20 << 30, 8)));
        assert_eq!(default_count(&auto, st.size), 4);
        assert_eq!(default_count(&Conf::parse(""), st.size), 4);
        // a larger reserve declared for it: fewer
        let reserve = Conf::parse("RUNYARD_MEMORY_RESERVE=8G\n");
        assert_eq!(default_count(&reserve, st.size), 3);
        // a number is taken as it is
        let six = Conf::parse("RUNYARD_MAX_CONCURRENT_JOBS=6\n");
        assert_eq!(default_count(&six, st.size), 6);
        // a host that does not say its size (an older runyard), or says nothing that reads
        for text in [
            "RUNYARD-VERSION runyard 0.22.0\nRUNYARD-CONF\n",
            "RUNYARD-SIZE  \nRUNYARD-CONF\n",
            "RUNYARD-SIZE x 8\nRUNYARD-CONF\n",
        ] {
            let st = parse_state(text);
            assert_eq!(st.size, None, "{text}");
            assert_eq!(default_count(&auto, st.size), 2);
        }
        assert!(STATE_SCRIPT.contains("RUNYARD-SIZE"));
    }

    #[test]
    fn a_declaration_cannot_set_a_value_below_its_floor() {
        for (config, want) in [
            (
                "memory-reserve = \"512M\"",
                "memory-reserve must be auto or between 1G and 1024G, not 512M",
            ),
            (
                "tasks-per-job = 100",
                "tasks-per-job must be between 512 and 65536, not 100",
            ),
            (
                "memory-stop-after-seconds = 1",
                "memory-stop-after-seconds must be between 10 and 600, not 1",
            ),
            (
                "cpu-gate-close-seconds = 5",
                "cpu-gate-close-seconds must be between 30 and 900, not 5",
            ),
            (
                "job-size-prior = 0",
                "job-size-prior must be between 10 and 100, not 0",
            ),
        ] {
            let e = parse(&format!("[defaults]\nconfig = {{ {config} }}\n[hosts.a]\n"))
                .err()
                .unwrap();
            assert!(e.contains("[defaults.config]") && e.contains(want), "{e}");
        }
        // within the ranges, for one host over the defaults
        let f = parse(
            "[defaults]\nconfig = { memory-reserve = \"auto\", job-size-margin = 30 }\n[hosts.a]\nconfig = { memory-reserve = \"6G\", swap-per-job = \"0M\" }\n[hosts.b]\n",
        )
        .unwrap();
        let get = |h: usize, k: &str| {
            f.hosts[h]
                .config
                .iter()
                .find(|(x, _)| x.name == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get(0, "memory-reserve").as_deref(), Some("6G"));
        assert_eq!(get(0, "swap-per-job").as_deref(), Some("0M"));
        assert_eq!(get(0, "job-size-margin").as_deref(), Some("30"));
        assert_eq!(get(1, "memory-reserve").as_deref(), Some("auto"));
    }

    #[test]
    fn plans_config_removals_and_adds_in_order() {
        let f = fleet(FILE);
        let mut s = state(
            &[
                ("acme.BetaRun-dev.1", "acme/BetaRun-dev"),
                ("old-alpha", "acme/BetaRun-dev"),
                ("gone-1", "acme/gone"),
                ("acme.paper-2026.1", "acme/paper-2026"),
            ],
            "RUNYARD_MAX_CONCURRENT_JOBS=2\n",
        );
        // a host that keeps old runners whose replacements could not be added
        s.version = Some("runyard 0.14.1 (abcdef1)".into());
        let p = plan_host(&f, &f.hosts[0], &s, Some(&rel((0, 10, 0))));
        assert_eq!(
            p.steps,
            vec![
                Step::Config {
                    key: "max-concurrent-jobs",
                    from: "2".into(),
                    to: "3".into()
                },
                // declared 20, and the host has none set: its default is auto (0.23)
                Step::Config {
                    key: "min-free-gib",
                    from: "auto".into(),
                    to: "20".into()
                },
            ]
            .into_iter()
            .filter(|s| !matches!(s, Step::Config { from, to, .. } if from == to))
            .chain([
                // the number of runners follows the new limit (3), not the old one (2), and
                // the declared `count = 1` of paper-2026 is ignored (0.21)
                Step::Add {
                    repo: "acme/BetaRun-dev".into(),
                    base: "acme.BetaRun-dev".into(),
                    count: 3,
                    have: vec![1]
                },
                Step::Add {
                    repo: "acme/paper-2026".into(),
                    base: "acme.paper-2026".into(),
                    count: 3,
                    have: vec![1]
                },
                Step::Remove {
                    instance: "gone-1".into(),
                    repo: Some("acme/gone".into()),
                    why: "not declared for this host".into(),
                    after_add: None
                },
                Step::Remove {
                    instance: "old-alpha".into(),
                    repo: Some("acme/BetaRun-dev".into()),
                    why: "not named after its repository; replaced by the runners added above"
                        .into(),
                    after_add: Some("acme/BetaRun-dev".into())
                },
            ])
            .collect::<Vec<_>>()
        );
        assert!(p.in_sync.is_empty(), "{:?}", p.in_sync);
    }

    #[test]
    fn a_host_as_declared_has_no_steps_and_org_records_are_left_alone() {
        let f = fleet(FILE);
        let mut s = state(
            &[("acme.paper-2026.1", "acme/paper-2026"), ("shared", "acme")],
            "RUNYARD_MAX_CONCURRENT_JOBS=1\nRUNYARD_GITHUB_SHARE=2/2\n",
        );
        s.knows_share = true;
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 20, 0))));
        assert!(p.steps.is_empty(), "{:?}", p.steps);
        assert_eq!(p.notes.len(), 1);
        assert!(p.notes[0].contains("left alone"));
    }

    #[test]
    fn a_runner_github_no_longer_has_is_registered_again() {
        let f = fleet(FILE);
        let mut s = state(
            &[("acme.paper-2026.1", "acme/paper-2026")],
            "RUNYARD_MAX_CONCURRENT_JOBS=1\n",
        );
        s.gone.insert("acme.paper-2026.1".into());
        s.can_reregister = true;
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 20, 0))));
        assert_eq!(
            p.steps,
            vec![Step::Reregister {
                repo: "acme/paper-2026".into(),
                base: "acme.paper-2026".into(),
                count: 1,
                members: vec![1],
            }]
        );
        // not shown as already as declared
        assert!(p.in_sync.is_empty(), "{:?}", p.in_sync);
        assert!(describe(&p.steps[0]).starts_with("register acme/paper-2026: #1 again"));
        // a host whose runyard cannot do it: said, nothing planned
        s.can_reregister = false;
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 20, 0))));
        assert!(p.steps.is_empty(), "{:?}", p.steps);
        assert!(
            p.notes
                .iter()
                .any(|n| n.contains("cannot register them again")),
            "{:?}",
            p.notes
        );
    }

    #[test]
    fn the_host_says_it_can_register_again_and_ids_of_removed_runners() {
        let st = parse_state(
            "RUNYARD-VERSION runyard 0.23.0\nRUNYARD-REREGISTER\nRUNYARD-DEREG {\"instance\":\"o.r.1\",\"url\":\"https://github.com/o/r\",\"runner_name\":\"m-1\",\"runner_id\":42}\nRUNYARD-RECORD o.r.1\n{\"url\":\"https://github.com/o/r\",\"runner_name\":\"m-1\"}\nRUNYARD-CONF\n",
        );
        assert!(st.can_reregister);
        assert_eq!(st.pending[0].runner_id, Some(42));
        assert_eq!(st.records[0].runner_name, "m-1");
        let old = parse_state(
            "RUNYARD-VERSION runyard 0.22.0\nRUNYARD-DEREG {\"instance\":\"o.r.1\",\"url\":\"https://github.com/o/r\",\"runner_name\":\"m-1\"}\n",
        );
        assert!(!old.can_reregister);
        assert_eq!(old.pending[0].runner_id, None);
    }

    #[test]
    fn an_organization_served_as_a_whole_is_one_registration() {
        use crate::cli::discover::Found;
        let text =
            "[hosts.host-a]\nserve = [\"lab\", \"acme/x\"]\n[hosts.host-b]\nserve = [\"acme/x\"]\n";
        let mut f = parse(text).unwrap();
        let mut found = BTreeMap::new();
        found.insert(
            "lab".to_string(),
            vec![Found {
                full: "lab/model".into(),
                why: "ci.yml".into(),
                id: 5,
            }],
        );
        let orgs: BTreeSet<String> = ["lab".to_string()].into_iter().collect();
        f.expand(&found, &orgs).unwrap();
        let org = f.repos.iter().find(|r| r.full == "lab").unwrap();
        assert_eq!(org.hosts, vec!["host-a"]);
        assert_eq!(org.base, "lab");
        assert_eq!(org.group.len(), 1);
        assert!(f.repos.iter().all(|r| r.full != "lab/model"));
        // a runner of the organization is kept, one of an organization not served is left alone
        let s = state(
            &[("lab.1", "lab"), ("other.1", "other-org")],
            "RUNYARD_MAX_CONCURRENT_JOBS=2\n",
        );
        let mut s12 = s.clone();
        s12.version = Some("runyard 0.20.0 (abcdef1)".into());
        let p = plan_host(&f, &f.hosts[0], &s12, Some(&rel((0, 12, 0))));
        assert!(
            p.steps.iter().any(|x| matches!(x, Step::Add { repo, have, count: 2, .. } if repo == "lab" && have == &vec![1])),
            "{:?}",
            p.steps
        );
        assert!(
            p.notes
                .iter()
                .any(|n| n.contains("other-org") && n.contains("left alone"))
        );
        // the organization is no longer served here: its runner goes
        let p = plan_host(&f, &f.hosts[1], &s12, Some(&rel((0, 12, 0))));
        assert!(
            p.steps
                .iter()
                .any(|x| matches!(x, Step::Remove { instance, .. } if instance == "lab.1"))
        );
        // settings of a repository of an organization served as a whole: refused
        let mut f = parse("[hosts.a]\nserve = [\"lab\"]\n[repos.\"lab/model\"]\nruns-on = false\n")
            .unwrap();
        let e = f.expand(&found, &orgs).err().unwrap_or_default();
        assert!(e.contains("served as a whole"), "{e}");
    }

    #[test]
    fn extra_members_are_scaled_down_by_add() {
        let f = fleet(FILE);
        let s = state(
            &[
                ("acme.paper-2026.1", "acme/paper-2026"),
                ("acme.paper-2026.2", "acme/paper-2026"),
            ],
            // the seats were lowered to 1: the idle runner above goes
            "RUNYARD_MAX_CONCURRENT_JOBS=1\n",
        );
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 10, 0))));
        assert_eq!(
            p.steps,
            vec![Step::Add {
                repo: "acme/paper-2026".into(),
                base: "acme.paper-2026".into(),
                count: 1,
                have: vec![1, 2]
            }]
        );
    }

    #[test]
    fn runners_that_update_themselves_are_registered_again() {
        let f = fleet(FILE);
        let mut s = state(
            &[("acme.paper-2026.1", "acme/paper-2026")],
            "RUNYARD_MAX_CONCURRENT_JOBS=1\n",
        );
        s.records[0].direct = false;
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 20, 0))));
        assert_eq!(
            p.steps,
            vec![Step::Switch {
                repo: "acme/paper-2026".into(),
                base: "acme.paper-2026".into(),
                count: 1,
                members: vec![1],
                labels: None,
            }]
        );
        assert!(describe(&p.steps[0]).contains("keeps the actions/runner version"));
        // already switched: as declared
        s.records[0].direct = true;
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 20, 0))));
        assert!(p.steps.is_empty(), "{:?}", p.steps);
        // what the host reports
        let st = parse_state(
            "RUNYARD-VERSION runyard 0.18.0 (abc)\nRUNYARD-RECORD acme.paper-2026.1\n{\"url\": \"https://github.com/acme/paper-2026\", \"start\": \"direct\"}\nRUNYARD-CONF\n",
        );
        assert!(st.records[0].direct);
    }

    #[test]
    fn a_host_whose_install_runs_the_wrong_program_is_updated_by_bootstrap() {
        assert!(!detach_works("runyard 0.21.0-DEV.77 (11333e1, dev build)"));
        assert!(!detach_works("runyard 0.21.0-DEV (1312348, dev build)"));
        assert!(detach_works("runyard 0.21.0-DEV.80 (abc1234, dev build)"));
        assert!(detach_works("runyard 0.21.0 (abc1234)"));
        assert!(detach_works("runyard 0.22.0-DEV.3 (abc1234, dev build)"));
        assert!(!detach_works("garbage"));
        let st = parse_state(
            "RUNYARD-VERSION runyard 0.21.0-DEV.74 (0a7f343, dev build)\nRUNYARD-INSTALL\nRUNYARD-CONF\n",
        );
        assert!(!st.can_install);
        let st = parse_state(
            "RUNYARD-VERSION runyard 0.21.0-DEV.81 (abc1234, dev build)\nRUNYARD-INSTALL\nRUNYARD-CONF\n",
        );
        assert!(st.can_install);
    }

    #[test]
    fn a_setting_under_its_old_name_on_the_host_counts_under_the_new_one() {
        let f = parse("[hosts.a]\nchannel = \"dev\"\n").unwrap();
        let st = parse_state(
            "RUNYARD-VERSION runyard 0.21.0-DEV.74 (abc1234, dev build)\nRUNYARD-CONF\nRUNYARD_FOLLOW=dev\n",
        );
        assert_eq!(
            st.conf.values.get("RUNYARD_CHANNEL").map(String::as_str),
            Some("dev")
        );
        let p = plan_host(&f, &f.hosts[0], &st, None);
        assert!(
            !p.steps.iter().any(|s| matches!(s, Step::Config { .. })),
            "{:?}",
            p.steps
        );
    }

    #[test]
    fn ci_runs_on_names_the_labels_of_the_hosts() {
        let f = fleet("[hosts.a]\nserve = [\"acme/x\"]\n");
        assert_eq!(
            runs_on_of(&f, &f.repos[0]),
            Ok(r#"["self-hosted","Linux","X64","runyard"]"#.to_string())
        );
        let f = fleet(
            "[defaults]\nconfig = { labels = \"lab\" }\nserve = [\"acme/x\"]\n\n[hosts.a]\n\n[hosts.b]\n",
        );
        assert_eq!(
            runs_on_of(&f, &f.repos[0]),
            Ok(r#"["self-hosted","Linux","X64","lab"]"#.to_string())
        );
        // hosts of one repository with different labels: some would never get its jobs
        let f = fleet(
            "[defaults]\nconfig = { labels = \"lab\" }\nserve = [\"acme/x\"]\n\n[hosts.a]\n\n[hosts.b]\nconfig = { labels = \"gpu\" }\n",
        );
        let e = runs_on_of(&f, &f.repos[0]).unwrap_err();
        assert!(e.contains("different labels"), "{e}");
    }

    #[test]
    fn a_setting_changed_on_the_host_and_not_declared_goes_back_to_the_default() {
        let f = fleet(FILE);
        let s = state(
            &[("acme.paper-2026.1", "acme/paper-2026")],
            "RUNYARD_MAX_CONCURRENT_JOBS=1\nRUNYARD_LABELS=gpu\nRUNYARD_OS_UPDATE=on\n",
        );
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 10, 0))));
        // the runners registered with gpu are registered again with the default
        assert_eq!(
            p.steps,
            vec![
                Step::Config {
                    key: "labels",
                    from: "gpu".into(),
                    to: "runyard".into()
                },
                Step::Switch {
                    repo: "acme/paper-2026".into(),
                    base: "acme.paper-2026".into(),
                    count: 1,
                    members: vec![1],
                    labels: Some("runyard".into()),
                }
            ],
            "the default written out (os-update on) is no change"
        );
        assert!(describe(&p.steps[1]).contains("#1 registered again with the labels runyard"));
        assert!(
            p.notes.iter().any(|n| n
                == "labels: the host has gpu, set there and not in the file; back to the default runyard (declare it to keep it)"),
            "{:?}",
            p.notes
        );
        assert_eq!(
            f.hosts[1]
                .from
                .get("max-concurrent-jobs")
                .map(String::as_str),
            Some("[hosts.host-b.config]")
        );
    }

    #[test]
    fn an_older_host_is_updated_last() {
        let f = fleet(FILE);
        let s = state(
            &[("gone-1", "acme/gone")],
            "RUNYARD_MAX_CONCURRENT_JOBS=1\n",
        );
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 20, 1))));
        assert!(
            matches!(p.steps.last(), Some(Step::Update { .. })),
            "{:?}",
            p.steps
        );
        assert!(
            matches!(p.steps.first(), Some(Step::Add { .. })),
            "{:?}",
            p.steps
        );
        let q = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 20, 0))));
        assert!(!q.steps.iter().any(|x| matches!(x, Step::Update { .. })));
    }

    #[test]
    fn a_new_version_that_waits_for_a_change_is_named_in_the_plan() {
        let f = fleet(FILE);
        let text = "RUNYARD-VERSION runyard 0.21.0 (abc1234)\nRUNYARD-FOLLOW 2026-12-14T18:05:00Z blocked v0.22.0 needs a change before it replaces 0.21.0: /etc/runyard/runyard.conf line 3: follow = nightly: set follow in the declaration\nRUNYARD-CONF\nRUNYARD_MAX_CONCURRENT_JOBS=1\n";
        let s = parse_state(text);
        assert!(
            s.follow_last
                .as_deref()
                .is_some_and(|l| l.contains(" blocked "))
        );
        assert_eq!(s.conf.values.len(), 1);
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 21, 0))));
        assert!(
            p.notes
                .iter()
                .any(|n| n.starts_with("v0.22.0 needs a change")
                    && n.contains("follow = nightly")
                    && n.ends_with("(looked 2026-12-14T18:05:00Z)")),
            "{:?}",
            p.notes
        );
        // a look that went well says nothing here
        let s = parse_state(
            "RUNYARD-VERSION runyard 0.21.0 (abc1234)\nRUNYARD-FOLLOW 2026-12-14T18:05:00Z ok up to date\nRUNYARD-CONF\n",
        );
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 21, 0))));
        assert!(
            !p.notes.iter().any(|n| n.contains("up to date")),
            "{:?}",
            p.notes
        );
    }

    #[test]
    fn sync_installs_the_declared_build_and_takes_a_host_back_only_when_pinned() {
        let f = fleet(FILE);
        let mut s = state(
            &[("acme.paper-2026.1", "acme/paper-2026")],
            "RUNYARD_MAX_CONCURRENT_JOBS=1\n",
        );
        s.records[0].direct = true;
        let update = |p: &HostPlan| {
            p.steps.iter().find_map(|x| match x {
                Step::Update { to, down, .. } => Some((to.token(), *down)),
                _ => None,
            })
        };
        // older than the latest release: updated now, whatever its nightly look would do
        s.version = Some("runyard 0.21.0 (abc1234)".into());
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 22, 0))));
        assert_eq!(update(&p), Some(("v0.22.0".into(), false)), "{:?}", p.steps);
        assert_eq!(
            describe(p.steps.last().unwrap()),
            "update    0.21.0 (abc1234) -> 0.22.0 (after the running jobs)"
        );
        // a development build of the next version is newer than the release: left, and said
        s.version = Some("runyard 0.23.0-DEV (abc1234, dev build)".into());
        let p = plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 22, 0))));
        assert_eq!(update(&p), None, "{:?}", p.steps);
        assert!(
            p.notes.iter().any(|n| n.contains("newer than v0.22.0")
                && n.contains("(the latest release)")
                && n.contains("version = \"0.22.0\"")),
            "{:?}",
            p.notes
        );
        // pinned: taken back, and the plan says so
        let pin = Wanted::release("v0.22.0", true).unwrap();
        let p = plan_host(&f, &f.hosts[1], &s, Some(&pin));
        assert_eq!(update(&p), Some(("v0.22.0".into(), true)));
        assert!(describe(p.steps.last().unwrap()).starts_with("downgrade 0.23.0-DEV"));
        // the newest development build: by commit
        let c = "0123456789abcdef0123456789abcdef01234567";
        let dev = Wanted {
            build: Build::Dev(c.into()),
            version: None,
            pinned: false,
            title: None,
            instead: None,
        };
        s.version = Some("runyard 0.23.0-DEV (0123456, dev build)".into());
        assert_eq!(update(&plan_host(&f, &f.hosts[1], &s, Some(&dev))), None);
        s.version = Some("runyard 0.22.0 (abc1234)".into());
        assert_eq!(
            update(&plan_host(&f, &f.hosts[1], &s, Some(&dev))),
            Some((format!("dev@{c}"), false))
        );
        // standing in for the default branch's commit that has none: the plan says so
        let instead = Wanted {
            title: Some("v0.22.0-DEV.49".into()),
            instead: Some("8314bd0 (its build ended: failure)".into()),
            ..dev.clone()
        };
        let p = plan_host(&f, &f.hosts[1], &s, Some(&instead));
        assert_eq!(
            describe(p.steps.last().unwrap()),
            "update    0.22.0 (abc1234) -> 0.22.0-DEV.49 (0123456), not 8314bd0 (its build ended: failure) (after the running jobs)"
        );
        // the same version: nothing; no answer about the newest build: nothing either
        assert_eq!(
            update(&plan_host(&f, &f.hosts[1], &s, Some(&rel((0, 22, 0))))),
            None
        );
        assert_eq!(update(&plan_host(&f, &f.hosts[1], &s, None)), None);
    }

    #[test]
    fn the_declaration_names_the_build_and_writes_the_hosts_follow_setting() {
        let f = parse(
            "[defaults]\nchannel = \"dev\"\n[hosts.a]\n[hosts.b]\nversion = \"0.20.0\"\n[hosts.c]\nchannel = \"release\"\n",
        )
        .unwrap();
        let want = |n: usize| f.hosts[n].want.clone();
        let follow = |n: usize| {
            f.hosts[n]
                .config
                .iter()
                .find(|(k, _)| k.name == "channel")
                .map(|(_, v)| v.clone())
        };
        assert_eq!((want(0), follow(0).as_deref()), (Want::Dev, Some("dev")));
        assert_eq!(
            (want(1), follow(1).as_deref()),
            (Want::Pin(Build::Release("v0.20.0".into())), Some("off"))
        );
        assert_eq!(
            f.hosts[1].from.get("channel").map(String::as_str),
            Some("[hosts.b] version")
        );
        assert_eq!(
            (want(2), follow(2).as_deref()),
            (Want::Release, Some("release"))
        );
        // nothing declared: the latest release, and the host's setting is its default
        let g = parse("[hosts.a]\n").unwrap();
        assert_eq!(g.hosts[0].want, Want::Release);
        assert!(g.hosts[0].config.is_empty());
        // follow under config, a wrong channel or version: the file is to be changed
        let e = parse("[hosts.a]\nconfig = { follow = \"dev\" }\n")
            .err()
            .unwrap();
        assert!(
            e.contains("line 2") && e.contains("channel = \"release\""),
            "{e}"
        );
        let e = parse("[hosts.a]\nchannel = \"nightly\"\n").err().unwrap();
        assert!(e.contains("[hosts.a] channel: 'nightly'"), "{e}");
        let e = parse("[hosts.a]\nversion = \"0.20\"\n").err().unwrap();
        assert!(
            e.contains("[hosts.a] version: '0.20' names no build"),
            "{e}"
        );
        assert_eq!(pin_of("0.20.0"), Some(Build::Release("v0.20.0".into())));
        assert_eq!(pin_of("v0.20.0"), Some(Build::Release("v0.20.0".into())));
        assert!(matches!(
            pin_of("dev@0123456789abcdef0123456789abcdef01234567"),
            Some(Build::Dev(_))
        ));
        // a commit as `update --dev` takes it: its first 12 digits or more
        assert_eq!(
            pin_of("dev@0123456789AB"),
            Some(Build::Dev("0123456789ab".into()))
        );
        assert_eq!(pin_of("dev@0123456789a"), None);
        assert_eq!(pin_of("dev@0123456789ag"), None);
        // a release with its v is taken, and the file is to say it without
        let w = parse("[hosts.a]\nversion = \"v0.20.0\"\n").unwrap();
        assert_eq!(
            w.warnings,
            vec!["[hosts.a] version: write \"0.20.0\" (runyard names a release without its v)"]
        );
        assert!(
            parse("[hosts.a]\nversion = \"0.20.0\"\n")
                .unwrap()
                .warnings
                .is_empty()
        );
    }

    #[test]
    fn a_host_says_whether_it_has_host_install() {
        assert!(
            parse_state(
                "RUNYARD-VERSION runyard 0.21.0 (abc1234)\nRUNYARD-INSTALL\nRUNYARD-CONF\n"
            )
            .can_install
        );
        assert!(
            !parse_state("RUNYARD-VERSION runyard 0.20.0 (abc1234)\nRUNYARD-CONF\n").can_install
        );
    }

    #[test]
    fn a_host_says_whether_its_sync_writes_events() {
        let st = parse_state(
            "RUNYARD-VERSION runyard 0.22.0-DEV.30 (abc1234)\nRUNYARD-INSTALL\nRUNYARD-EVENTS\nRUNYARD-CONF\n",
        );
        assert!(st.events);
        // one of before is sent a job without the field, which it would refuse
        assert!(
            !parse_state(
                "RUNYARD-VERSION runyard 0.21.1 (abc1234)\nRUNYARD-INSTALL\nRUNYARD-CONF\n"
            )
            .events
        );
        let job = crate::host::sync_job::Job {
            steps: vec![],
            wait_timeout: 60,
            received: 0,
            events: false,
            install: None,
        };
        // a job for a host of before carries neither (it refuses unknown fields)
        let text = serde_json::to_string(&job).unwrap();
        assert!(!text.contains("events") && !text.contains("install"));
    }

    #[test]
    fn versions_with_a_pre_release_are_read() {
        assert_eq!(triple_of("0.20.0"), Some((0, 20, 0)));
        assert_eq!(triple_of("0.21.0-DEV"), Some((0, 21, 0)));
        assert_eq!(triple_of("1.2.3-rc.1+build.5"), Some((1, 2, 3)));
        for bad in ["0.21", "v0.21.0", "0.21.0.1", "(abc1234,", "dev", ""] {
            assert_eq!(triple_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn state_parsing_and_versions() {
        let s = parse_state(
            "RUNYARD-VERSION runyard 0.7.2 (8b1a454)\nRUNYARD-RECORD a-1\n{  \"instance\": \"a-1\",  \"url\": \"https://github.com/o/r\"}\nRUNYARD-CONF\nRUNYARD_MAX_CONCURRENT_JOBS=3\n",
        );
        assert_eq!(s.records.len(), 1);
        assert_eq!(s.records[0].url, "https://github.com/o/r");
        assert_eq!(s.conf.values["RUNYARD_MAX_CONCURRENT_JOBS"], "3");
        assert_eq!(s.version_triple(), Some((0, 7, 2)));
        // follow MIN_HOST_VERSION, which each minor raises
        let (a, b, c) = MIN_HOST_VERSION;
        let dev = parse_state(&format!(
            "RUNYARD-VERSION runyard {a}.{b}.{c}-DEV (abc1234, dev build)\nRUNYARD-CONF\n"
        ));
        assert_eq!(dev.version_triple(), Some((a, b, c)));
        assert!(dev.new_enough());
        assert!(!s.new_enough());
        assert_eq!(s.program(), "runyard");
        let t = parse_state(&format!(
            "RUNYARD-VERSION runyard {a}.{b}.{c} (abc)\nRUNYARD-CONF\n"
        ));
        assert!(t.new_enough());
        let older = format!(
            "RUNYARD-VERSION runyard {a}.{}.3 (abc)\nRUNYARD-CONF\n",
            b - 1
        );
        assert!(!parse_state(&older).new_enough());
        assert_eq!(t.program(), "runyard");
        assert!(parse_state("RUNYARD-VERSION none\n").version.is_none());
        let u = parse_state(
            "RUNYARD-VERSION runyard 0.8.0 (abc)\nRUNYARD-DEREG {\"instance\":\"x-1\",\"url\":\"https://github.com/o/r\",\"runner_name\":\"h-r-1\"}\nRUNYARD-SYNC step 2/3: waiting for x-1\nRUNYARD-CONF\n",
        );
        assert_eq!(u.pending.len(), 1);
        assert_eq!(u.pending[0].runner_name, "h-r-1");
        assert_eq!(
            u.sync_running.as_deref(),
            Some(": step 2/3: waiting for x-1").map(|s| &s[2..])
        );
    }
}
