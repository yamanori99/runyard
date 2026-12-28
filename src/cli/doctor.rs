//! `runyard doctor`: checks of the host and its runners. Every check says what it found;
//! a check that cannot decide says "could not determine" instead of guessing.

use crate::instance::{self, Instance};
use crate::sys::{self, Host};
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use crate::report::{Check, Level};

fn c(level: Level, name: &str, detail: impl Into<String>) -> Check {
    Check {
        level,
        name: name.to_string(),
        detail: detail.into(),
    }
}

pub struct Options {
    pub plain: bool,
    pub json: bool,
    pub verbose: bool,
    /// The checks as events (JSON lines), for the machine that asked over SSH to lay out.
    pub events: bool,
    pub offline: bool,
    pub expected_os: String,
}

pub fn run(host: &Host, opts: &Options) -> Result<i32, String> {
    if opts.events {
        crate::host::read_from_machine();
    }
    let checks = collect(host, opts);
    if opts.plain {
        print_plain(&checks);
    } else if opts.json {
        crate::out::data(&format!(
            "{:#}",
            json(&crate::cli::status::hostname(host), &checks)
        ));
    } else {
        let mut rp = if opts.events {
            crate::report::Report::json_stdout()
        } else {
            crate::report::Report::stdout(opts.verbose)
        };
        report(&mut rp, &crate::cli::status::hostname(host), &checks);
    }
    Ok(if checks.iter().any(|x| x.level == Level::Fail) {
        1
    } else {
        0
    })
}

/// The checks, said: a heading, each check, the counts as the last line.
pub fn report(rp: &mut crate::report::Report, host_name: &str, checks: &[Check]) {
    rp.heading(host_name, Some("runyard doctor"));
    for x in checks {
        rp.emit(crate::report::Event::Check(x.clone()));
    }
    let ok = !checks.iter().any(|x| x.level == Level::Fail);
    rp.verdict(ok, &crate::report::counts(checks), None);
}

/// The checks as `doctor --json` prints them. `schema` changes when a field changes meaning or
/// goes; a new field leaves it as it is.
pub fn json(host_name: &str, checks: &[Check]) -> serde_json::Value {
    let count = |l: Level| checks.iter().filter(|x| x.level == l).count();
    serde_json::json!({
        "schema": 1,
        "host": host_name,
        "version": env!("RUNYARD_VERSION_LONG"),
        "checks": checks,
        "counts": {
            "ok": count(Level::Ok),
            "warn": count(Level::Warn),
            "fail": count(Level::Fail),
            "unknown": count(Level::Unknown),
            "skip": count(Level::Skip),
        },
    })
}

/// One line per check in a fixed format: what runyard-update reads after an update (that of an
/// older version too), so its format stays.
pub fn print_plain(checks: &[Check]) {
    let width = checks.iter().map(|x| x.name.len()).max().unwrap_or(0);
    for x in checks {
        crate::out::data(&format!(
            "[{:<7}] {:<width$}  {}",
            x.level.tag(),
            x.name,
            x.detail,
            width = width
        ));
    }
    let count = |l: Level| checks.iter().filter(|x| x.level == l).count();
    crate::out::data("");
    crate::out::data(&format!(
        "summary: {} ok, {} warning(s), {} failure(s), {} could not be determined, {} skipped",
        count(Level::Ok),
        count(Level::Warn),
        count(Level::Fail),
        count(Level::Unknown),
        count(Level::Skip)
    ));
}

pub fn collect(host: &Host, opts: &Options) -> Vec<Check> {
    let mut out = vec![check_os(host, &opts.expected_os)];
    let conf = match host.conf() {
        Ok(conf) => {
            out.push(check_root_owned(host, sys::CONF, "config"));
            out.push(check_settings(&conf));
            conf
        }
        Err(e) => {
            out.push(c(Level::Fail, "config", e));
            sys::Conf::default()
        }
    };
    for f in ["job-started.sh", "job-completed.sh"] {
        out.push(check_hook(host, f));
    }
    out.push(check_version());
    out.push(check_release(host));
    out.push(check_runner_package(host));
    out.push(check_disk(host, &conf));
    out.push(check_memory(host));
    out.push(check_temperature(host));
    out.push(check_link(host));
    if opts.offline {
        out.push(c(Level::Skip, "network", "skipped (--offline)"));
    } else {
        out.extend(check_network());
    }
    out.extend(check_time_sync(opts.offline));
    out.push(check_reboot(host));
    out.push(check_pending_updates(host, &conf));
    out.push(check_unneeded_services(host, &conf));
    out.extend(check_os_update(host, &conf));
    out.push(check_inventory(host, &conf));
    out.push(check_master(host, &conf));
    out.extend(check_read_tokens(host, &conf));
    out.push(check_roles(host));
    out.push(check_auto_upgrades(host));
    out.push(check_unit_active("runyard-cleanup.timer", "cleanup timer"));
    out.push(check_unit_active("runyard-clock.timer", "clock timer"));
    let maint = crate::cli::status::maintenance(host);
    if maint.leftover() {
        out.push(c(
            Level::Fail,
            "maintenance",
            format!(
                "an update ({}) ended without starting its runners again ({}); {}",
                maint.text.as_deref().unwrap_or("state unknown"),
                if maint.drained.is_empty() {
                    "none recorded".to_string()
                } else {
                    maint.drained.join(", ")
                },
                crate::cli::status::recovery_hint()
            ),
        ));
    } else if let Some(m) = &maint.text {
        out.push(c(
            Level::Warn,
            "maintenance",
            format!("an update is running ({m}); runners it stopped come back when it ends"),
        ));
    }
    out.push(check_unit_active("runyard-wreck.timer", "wreck timer"));
    out.push(check_unit_active(
        "runyard-runner-update.timer",
        "runner update timer",
    ));
    out.push(check_runner_versions(host));
    out.push(check_last_online(host));
    out.push(check_job_network(&conf));
    out.push(
        match crate::host::update::channel::fresh_in(
            &host.p("/var/lib/runyard/follow/history"),
            &host.p("/opt/runyard/current"),
            &conf,
        ) {
            Ok(())
                if crate::host::update::channel::Channel::of(&conf)
                    == crate::host::update::channel::Channel::Off =>
            {
                c(
                    Level::Ok,
                    "current runyard",
                    "not checked: channel off (runyard sync keeps this host up to date)",
                )
            }
            Ok(()) => c(
                Level::Ok,
                "current runyard",
                "the channel made sure recently that this host runs a current runyard",
            ),
            Err(e) => c(Level::Fail, "current runyard", e),
        },
    );
    let held = crate::seat_limit::doctor(host, &conf);
    out.push(c(held.level, "seats held", held.detail));
    let (warn, share) = crate::host::master::share::report(&conf);
    out.push(c(
        if warn { Level::Warn } else { Level::Ok },
        "per job",
        share,
    ));
    out.extend(check_admin_homes(host));
    out.push(check_stale_scratch(host));
    let mut now_served = std::collections::BTreeSet::new();
    match instance::discover(host) {
        Ok(list) if list.is_empty() => out.push(c(Level::Warn, "instances", "no runners yet")),
        Ok(list) => {
            for i in &list {
                out.extend(check_instance(host, i, opts.offline));
                if let Ok(r) = &i.registration
                    && let Some((o, r)) = crate::cli::visibility::repo_of_url(&r.url)
                {
                    now_served.insert(format!("{o}/{r}").to_ascii_lowercase());
                }
            }
        }
        Err(e) => out.push(c(
            Level::Unknown,
            "instances",
            format!("could not determine: {e}"),
        )),
    }
    if !opts.offline {
        out.extend(check_served_before(host, &now_served));
    }
    out
}

/// The repositories this host served before (their runners removed since) are to stay private:
/// their run logs name this host. Each that became public is a warning.
fn check_served_before(host: &Host, now: &std::collections::BTreeSet<String>) -> Vec<Check> {
    use crate::cli::visibility::Visibility;
    let before: Vec<String> =
        crate::keep_private::served(&host.p(crate::host::Paths::get().var_lib))
            .into_iter()
            .filter(|r| !now.contains(r))
            .collect();
    let mut out = vec![];
    let mut private = 0;
    for full in &before {
        let Some((o, r)) = full.split_once('/') else {
            continue;
        };
        match crate::cli::visibility::of_repo(o, r) {
            Visibility::NotPublic => private += 1,
            Visibility::Public => out.push(c(
                Level::Warn,
                "served before",
                format!(
                    "{full} had runners on this host and is now public: its run logs name this host. Delete its workflow runs (gh run list -R {full}, gh run delete), or make it private again"
                ),
            )),
            Visibility::Unknown(why) => out.push(c(
                Level::Unknown,
                "served before",
                format!("could not check whether {full} is public: {why}"),
            )),
        }
    }
    if private > 0 {
        out.push(c(
            Level::Ok,
            "served before",
            format!("{private} repositories that had runners here are still private"),
        ));
    }
    out
}

pub fn check_os(host: &Host, expected: &str) -> Check {
    let Ok(text) = fs::read_to_string(host.p("/etc/os-release")) else {
        return c(
            Level::Unknown,
            "os",
            "could not determine: /etc/os-release is not readable",
        );
    };
    let kv = sys::parse_kv(&text);
    let id = kv.get("ID").map(String::as_str).unwrap_or("?");
    let ver = kv.get("VERSION_ID").map(String::as_str).unwrap_or("?");
    let pretty = kv
        .get("PRETTY_NAME")
        .cloned()
        .unwrap_or_else(|| format!("{id} {ver}"));
    if id == "ubuntu" && ver == expected {
        c(
            Level::Ok,
            "os",
            format!("{pretty} (the release runyard supports)"),
        )
    } else {
        c(
            Level::Fail,
            "os",
            format!("{pretty}; runyard supports Ubuntu {expected}"),
        )
    }
}

/// A file that jobs must not be able to change: root-owned and not writable by group or others.
fn check_root_owned(host: &Host, abs: &str, name: &str) -> Check {
    let path = host.p(abs);
    match fs::metadata(&path) {
        Err(e) => c(Level::Fail, name, format!("{abs}: {e}")),
        Ok(m) => {
            let owner_ok = m.uid() == 0 || host.is_fake();
            let writable_by_others = m.mode() & 0o022 != 0;
            if !owner_ok {
                c(
                    Level::Fail,
                    name,
                    format!("{abs} is owned by uid {}, not root", m.uid()),
                )
            } else if writable_by_others {
                c(
                    Level::Fail,
                    name,
                    format!(
                        "{abs} is writable by group or others (mode {:o})",
                        m.mode() & 0o777
                    ),
                )
            } else {
                c(
                    Level::Ok,
                    name,
                    format!("{abs} present, root-owned, not writable by others"),
                )
            }
        }
    }
}

fn check_hook(host: &Host, file: &str) -> Check {
    let abs = format!("{}/{file}", sys::HOOKS);
    let name = format!("hook {file}");
    let base = check_root_owned(host, &abs, &name);
    if base.level != Level::Ok {
        return base;
    }
    let args = if file == "job-started.sh" {
        "job-started"
    } else {
        "job-completed"
    };
    let want = crate::host::update::release::entry_point(
        &crate::host::Paths::get(),
        "runyard-clerk",
        args,
    );
    match fs::read_to_string(host.p(&abs)) {
        Ok(t) if t == want => c(Level::Ok, &name, format!("{abs} runs runyard-clerk {args}")),
        Ok(t) if t.contains("common.sh") => c(
            Level::Warn,
            &name,
            format!(
                "{abs} is the bash hook of a version before 0.7.0; update the host (runyard sync)"
            ),
        ),
        Ok(_) => c(
            Level::Warn,
            &name,
            format!(
                "{abs} is not the entry point this runyard installs; repair the host ({})",
                crate::host::on_machine("init")
            ),
        ),
        Err(e) => c(Level::Fail, &name, format!("cannot read {abs}: {e}")),
    }
}

/// The release in use and the command: the same program.
/// Which runyard this is: a release, or a development build (which only `--dev` installs).
fn check_version() -> Check {
    let v = env!("RUNYARD_VERSION_LONG");
    if crate::builds::is_release_build() {
        c(
            Level::Ok,
            "version",
            format!("runyard {v}, release {}", crate::builds::own_tag()),
        )
    } else {
        c(
            Level::Warn,
            "version",
            format!(
                "runyard {v} is a development build (of the default branch), not a release; to put the latest release here: channel = \"release\" for this host in your declaration, then runyard sync"
            ),
        )
    }
}

fn check_release(host: &Host) -> Check {
    let cur = host.p("/opt/runyard/current");
    let id = fs::read_link(&cur)
        .ok()
        .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()));
    let Some(id) = id else {
        return c(
            Level::Warn,
            "release",
            "no release in use (/opt/runyard/current); update the host",
        );
    };
    let bin = cur.join("bin/runyard");
    let Ok(a) = fs::read(&bin) else {
        return c(
            Level::Warn,
            "release",
            format!(
                "release {id} is from a version before 0.7.0 (no bin/runyard); update the host"
            ),
        );
    };
    if cur.join("maintenance/runyard-master.sh").exists()
        && let Err(e) = crate::host::update::release::check_links(&cur)
    {
        return c(
            Level::Fail,
            "release",
            format!(
                "{e}: runyard-master, runyard-wreck and runyard-clerk must be links to the program of release {id}; repair the host ({})",
                crate::host::on_machine("init")
            ),
        );
    }
    let roles = if cur.join("bin/runyard-master").exists() {
        ", which runyard-master, runyard-wreck and runyard-clerk link to"
    } else {
        ""
    };
    match fs::read(host.p("/usr/local/bin/runyard")) {
        Ok(b) if a == b => c(
            Level::Ok,
            "release",
            format!("{id} in use; /usr/local/bin/runyard is its program{roles}"),
        ),
        _ => c(
            Level::Warn,
            "release",
            format!(
                "/usr/local/bin/runyard differs from the program of release {id}; repair the host ({})",
                crate::host::on_machine("init")
            ),
        ),
    }
}

/// Every line of the settings file is a known setting with a valid value: a misspelt key would
/// otherwise be ignored without a word and its default used.
fn check_settings(conf: &sys::Conf) -> Check {
    let name = "settings";
    let mut bad = vec![];
    let mut old = vec![];
    for (var, value) in &conf.values {
        if var == "RUNYARD_ROOT" {
            if !value.starts_with('/') {
                bad.push(format!(
                    "RUNYARD_ROOT must be an absolute path, not '{value}'"
                ));
            }
            continue;
        }
        if let Some((n, _, why)) = crate::config::retired(var) {
            old.push(format!(
                "{var} ({n} is {why}; the next update removes the line)"
            ));
            continue;
        }
        match crate::config::key(var) {
            Err(_) => bad.push(format!(
                "unknown setting {var} (misspelt? it is ignored); known: RUNYARD_ROOT, {}",
                crate::config::KEYS
                    .iter()
                    .map(|k| k.var)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Ok(k) => {
                if let Err(e) = crate::config::check(k, value) {
                    bad.push(format!("{var}: {e}"));
                }
            }
        }
    }
    if bad.is_empty() && old.is_empty() {
        c(
            Level::Ok,
            name,
            format!(
                "{} setting(s) in {}, all known and valid; {}",
                conf.values.len(),
                sys::CONF,
                match crate::config::changed(conf) {
                    v if v.is_empty() => "all runyard's defaults".to_string(),
                    v => format!("differ from the defaults: {}", v.join(", ")),
                }
            ),
        )
    } else if bad.is_empty() {
        c(
            Level::Warn,
            name,
            format!(
                "{}: no longer used, so ignored: {}",
                sys::CONF,
                old.join("; ")
            ),
        )
    } else {
        c(
            Level::Fail,
            name,
            format!(
                "{}: {}. Fix with runyard config set <setting> <value>, or remove the line",
                sys::CONF,
                bad.join("; ")
            ),
        )
    }
}

/// The resident roles: each that is enabled must run, and runyard-observe's look must be fresh
/// (runyard-master gives no seat on an older one). A role that does not run is a failure, so
/// that the check after an update takes the update back (runyard-wreck restarts a role that
/// stopped once; one that cannot run stays down).
fn check_roles(host: &Host) -> Check {
    let name = "roles";
    let mut down = vec![];
    let mut running = vec![];
    for unit in [
        "runyard-master.service",
        "runyard-observe.service",
        "runyard-scout.service",
    ] {
        let enabled = sys::capture("systemctl", &["is-enabled", unit]);
        if enabled.stdout.trim() != "enabled" {
            continue;
        }
        let state = sys::capture("systemctl", &["is-active", unit]).stdout;
        match state.trim() {
            "active" => running.push(unit.trim_end_matches(".service")),
            s => down.push(format!(
                "{unit} is {}",
                if s.is_empty() { "unknown" } else { s }
            )),
        }
    }
    if !down.is_empty() {
        return c(
            Level::Fail,
            name,
            format!(
                "{}; no runner gets a seat without them (journalctl -u <unit> says why)",
                down.join(", ")
            ),
        );
    }
    if running.is_empty() {
        return c(
            Level::Skip,
            name,
            "no resident role is enabled on this host",
        );
    }
    if running.contains(&"runyard-observe") {
        let look = host.p(crate::host::master::seats::dir().join("observation.json"));
        let age = fs::metadata(&look)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs());
        match age {
            Some(a) if a <= 30 => {}
            Some(a) => {
                return c(
                    Level::Fail,
                    name,
                    format!(
                        "runyard-observe runs but its last look ({}) is {a} s old; runyard-master gives no seat on a look older than 10 s",
                        look.display()
                    ),
                );
            }
            None => {
                return c(
                    Level::Fail,
                    name,
                    format!(
                        "runyard-observe runs but has written no look ({}); runyard-master gives no seat without one",
                        look.display()
                    ),
                );
            }
        }
    }
    c(Level::Ok, name, format!("{} running", running.join(", ")))
}

/// Seats: runners beyond the job limit stay on standby (ExecCondition `host seat-check`), and
/// runyard-master moves seats to where they are needed.
fn check_master(host: &Host, conf: &sys::Conf) -> Check {
    let name = "seats";
    let Some(limit) = crate::host::master::enabled(conf) else {
        return c(
            Level::Ok,
            name,
            "off (no limit on concurrent jobs, max-concurrent-jobs 0): every runner stays online",
        );
    };
    let mut chk = check_unit_active("runyard-master.service", name);
    if chk.level == Level::Ok {
        let d = crate::host::master::demand::load(&host.p("/run/runyard-scout/out/demand.json"));
        let (how, problem) = crate::host::master::demand::summary(
            d.as_ref(),
            crate::host::master::demand::now_epoch(),
            crate::host::master::demand::load_started(
                &host.p("/run/runyard-scout/out/scout.started"),
            ),
        );
        chk.detail = format!(
            "at most {limit} runners online (one per job that may run); runyard-master.service active; seats go {how}"
        );
        if problem {
            chk.level = Level::Warn;
        }
        if let Some(u) = crate::host::master::demand::unserved_summary(
            d.as_ref(),
            crate::host::master::demand::now_epoch(),
        ) {
            chk.level = Level::Warn;
            chk.detail = format!("{}; {u}", chk.detail);
        }
        if let Some((e, _)) = crate::host::master::demand::expiry_summary(
            &host.p("/run/runyard-scout/out/token-expiry"),
            crate::host::master::demand::now_epoch(),
        ) {
            chk.level = Level::Warn;
            chk.detail = format!("{}; {e}", chk.detail);
        }
        if let Some(o) = crate::host::master::demand::org_summary(
            d.as_ref(),
            crate::host::master::demand::now_epoch(),
        ) {
            chk.level = Level::Fail;
            chk.detail = format!("{}; {o}", chk.detail);
        }
        if let Some(o) = crate::host::master::demand::public_summary(d.as_ref()) {
            chk.level = Level::Fail;
            chk.detail = format!("{}; {o}", chk.detail);
        }
        let stuck = crate::host::master::stuck::read(&host.p("/run/runyard-scout/out/stuck"));
        if let Some(s) = crate::host::master::stuck::summary(&stuck) {
            if chk.level == Level::Ok {
                chk.level = Level::Warn;
            }
            chk.detail = format!("{}; {s}", chk.detail);
        }
        let lost = crate::host::master::not_acquired::read(
            &host.p("/run/runyard-scout/out/not-acquired"),
            crate::host::master::demand::now_epoch(),
        );
        if let Some(s) = crate::host::master::not_acquired::summary(&lost) {
            if chk.level == Level::Ok {
                chk.level = Level::Warn;
            }
            chk.detail = format!("{}; {s}", chk.detail);
        }
    } else if chk.level == Level::Warn {
        chk.detail = format!(
            "{}; runners still wait for seats, but idle ones do not take turns, so some repositories may stay offline. runyard-wreck.timer starts it within 2 minutes; or update the host (runyard sync)",
            chk.detail
        );
    }
    chk
}

/// Read tokens: nothing gives a host one but `runyard token set`, and without one the host
/// neither sees the queue nor installs a new runyard by itself. Nothing is said when the
/// directory cannot be read (doctor without sudo): what is there cannot be told.
fn check_read_tokens(host: &Host, conf: &sys::Conf) -> Option<Check> {
    let name = "read tokens";
    let dir = host.p("/etc/runyard/tokens");
    if let Err(e) = std::fs::read_dir(&dir)
        && e.kind() == std::io::ErrorKind::PermissionDenied
    {
        return None;
    }
    let have = crate::host::master::demand::token_owners(&dir);
    let how = crate::host::on_machine("token set OWNER");
    if have.is_empty() {
        return Some(c(
            Level::Warn,
            name,
            format!(
                "none on this host: seats go by turns, not to the repositories whose jobs wait, and the host installs no new runyard by itself in its maintenance window (it cannot check a build's provenance); {how}"
            ),
        ));
    }
    let mut lacking: Vec<String> = crate::host::master::demand::served(&host.p(sys::RECORDS), conf)
        .values()
        .map(|s| s.owner.clone())
        .filter(|o| !have.iter().any(|h| h.eq_ignore_ascii_case(o)))
        .collect();
    lacking.sort();
    lacking.dedup();
    Some(if lacking.is_empty() {
        c(Level::Ok, name, format!("for {}", have.join(", ")))
    } else {
        c(
            Level::Warn,
            name,
            format!(
                "for {}, but none for {}, whose repositories this host serves: their queued jobs are not seen; {how}",
                have.join(", "),
                lacking.join(", ")
            ),
        )
    })
}

/// OS maintenance: its timer, its last result, and that nothing else reboots the host.
fn check_os_update(host: &Host, conf: &sys::Conf) -> Vec<Check> {
    let mut out = vec![];
    let name = "OS maintenance";
    let plan = match crate::host::update::osupdate::plan(conf, &crate::cli::status::hostname(host))
    {
        Ok(p) => p,
        Err(e) => return vec![c(Level::Fail, name, format!("invalid setting: {e}"))],
    };
    if !plan.enabled {
        out.push(c(Level::Warn, name, "off: packages are upgraded only by unattended-upgrades (security), reboots never happen; runyard config set os-update on"));
    } else {
        out.push(check_unit_active(
            "runyard-os-update.timer",
            "OS maintenance timer",
        ));
        let line = crate::cli::status::os_update_line(
            host,
            conf,
            &crate::cli::status::reboot_pending(host),
        )
        .unwrap_or_default();
        let last = if host.is_fake() {
            None
        } else {
            crate::host::update::osupdate::last(&crate::host::Paths::get())
        };
        let level = match &last {
            Some((_, r, _)) if r == "failed" => Level::Warn,
            _ => Level::Ok,
        };
        out.push(c(level, name, line));
    }
    if !host.is_fake() {
        let (line, problem) =
            crate::host::update::channel::summary(&crate::host::Paths::get(), conf);
        out.push(c(
            if problem { Level::Warn } else { Level::Ok },
            "channel",
            line,
        ));
    }
    // An automatic reboot by unattended-upgrades would not wait for running jobs.
    let o = sys::capture(
        "apt-config",
        &["dump", "Unattended-Upgrade::Automatic-Reboot"],
    );
    if o.ok {
        if o.stdout.contains("\"true\"") || o.stdout.contains("\"1\"") {
            out.push(c(Level::Fail, "automatic reboot", "unattended-upgrades may reboot the host by itself (Unattended-Upgrade::Automatic-Reboot is on), in the middle of jobs; update the host, which turns it off"));
        } else {
            out.push(c(
                Level::Ok,
                "automatic reboot",
                "unattended-upgrades never reboots; reboots happen drained, in OS maintenance",
            ));
        }
    }
    out
}

/// What jobs may reach (host/network.rs): the last check by runyard-master, which runners wait for.
fn check_job_network(conf: &sys::Conf) -> Check {
    use crate::host::master::network::{State, parse_allow, state};
    let except = conf
        .values
        .get("RUNYARD_ALLOW_NETWORKS")
        .and_then(|v| parse_allow(v).ok())
        .filter(|a| !a.is_empty())
        .map(|a| {
            format!(
                "; exceptions: {}",
                a.iter()
                    .map(|x| format!("{} ({})", x.net, x.reason))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .unwrap_or_default();
    let more: String = crate::host::master::network::declared_deny(conf)
        .iter()
        .map(|x| format!(", nor {} ({})", x.net, x.reason))
        .collect();
    // the first addresses past the router (network.rs looks every 6 hours): the site's own
    // network may be there, which no private range covers
    let past = crate::host::master::network::read_beyond();
    let declared = crate::host::master::network::declared_deny(conf);
    let open: Vec<String> = past
        .iter()
        .filter(|ip| !declared.iter().any(|d| d.net.contains(**ip)))
        .map(|ip| ip.to_string())
        .collect();
    let past_note = if open.is_empty() {
        String::new()
    } else {
        format!(
            "; past the router they reach {} too, which deny-networks does not cover (if it is your site's network, runyard sync suggests the range to declare)",
            open.join(" ")
        )
    };
    match state() {
        State::Ok => c(
            Level::Ok,
            "job network",
            format!("jobs reach the internet, not the LAN{more} (tried out){except}{past_note}"),
        ),
        State::Fail(e) => c(Level::Fail, "job network", e),
        State::Unknown => c(
            Level::Warn,
            "job network",
            "not checked since boot, so no runner goes online yet; runyard-probe checks it within a minute (sudo runyard host network-check does it now)",
        ),
    }
}

/// How the runners start and which actions/runner they run (host/listener.rs): those registered
/// before 0.18 update themselves until a sync registers them again; the others get new versions
/// from runyard-runner-update. One that GitHub turned away as too old (exit status 7) fails.
fn check_runner_versions(host: &Host) -> Check {
    use crate::host::runner::listener::{self, Start, Version};
    let dir = host.p(sys::RECORDS);
    let mut names: Vec<String> = fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .strip_suffix(".json")
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    if names.is_empty() {
        return c(Level::Ok, "runner version", "no runners recorded");
    }
    let target = fs::read_to_string(host.p("/var/lib/runyard/runner/target"))
        .ok()
        .and_then(|t| listener::parse_target(&t))
        .map(|t| t.version)
        .into_iter()
        .chain(listener::pinned().ok().map(|p| p.version))
        .max();
    let mut own: Vec<String> = vec![];
    let mut behind: Vec<String> = vec![];
    let mut refused: Vec<String> = vec![];
    let mut versions: std::collections::BTreeMap<Version, u32> = Default::default();
    for n in &names {
        let i = listener::parse_info(
            &fs::read_to_string(dir.join(format!("{n}.json"))).unwrap_or_default(),
        );
        let shown = instance::display_of(n);
        match i.start {
            Start::Old => own.push(shown),
            Start::Direct => {
                if let Some(v) = i.version {
                    *versions.entry(v).or_default() += 1;
                    if target.is_some_and(|t| v < t) {
                        behind.push(format!("{shown} ({v})"));
                    }
                }
                let unit = instance::unit_for(n);
                let o = sys::capture(
                    "systemctl",
                    &["show", "-p", "ActiveState", "-p", "ExecMainStatus", &unit],
                );
                if o.stdout.contains("ExecMainStatus=7") && !o.stdout.contains("ActiveState=active")
                {
                    refused.push(shown);
                }
            }
        }
    }
    let have = versions
        .iter()
        .map(|(v, k)| format!("{v} ({k})"))
        .collect::<Vec<_>>()
        .join(", ");
    let t = target.map(|t| t.to_string()).unwrap_or_else(|| "?".into());
    if !refused.is_empty() {
        return c(
            Level::Fail,
            "runner version",
            format!(
                "GitHub turned {} away as too old (exit status 7); runyard-runner-update installs {t} within the hour (sudo systemctl start runyard-runner-update.service does it now)",
                refused.join(", ")
            ),
        );
    }
    if !own.is_empty() {
        return c(
            Level::Warn,
            "runner version",
            format!(
                "{} were registered before 0.18 and still update themselves; the next `runyard sync` registers them again so that runyard keeps their version",
                own.join(", ")
            ),
        );
    }
    if !behind.is_empty() {
        return c(
            Level::Warn,
            "runner version",
            format!(
                "{} not on actions/runner {t} yet; each moves when idle (runyard-runner-update, hourly)",
                behind.join(", ")
            ),
        );
    }
    c(
        Level::Ok,
        "runner version",
        format!("actions/runner {have}, kept by runyard (latest known here: {t})"),
    )
}

/// Runners on standby long enough that GitHub would soon remove them (14 days without a
/// connection): runyard-master brings each online after 7 days (host/keepalive.rs), so this is
/// reached only when that cannot happen (no idle runner for days, runyard-master stopped).
fn check_last_online(host: &Host) -> Check {
    use crate::host::master::keepalive::{FAIL_DAYS, dir, overdue};
    let names: Vec<String> = fs::read_dir(host.p(sys::RECORDS))
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .strip_suffix(".json")
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    let offline: Vec<String> = names
        .iter()
        .map(|n| instance::unit_for(n))
        .filter(|u| !sys::capture("systemctl", &["is-active", "-q", u.as_str()]).ok)
        .collect();
    let now = crate::host::master::demand::now_epoch();
    let late = overdue(&dir(&host.p("/var/lib/runyard")), &offline, now);
    let shown = |u: &str| {
        names
            .iter()
            .find(|n| instance::unit_for(n) == u)
            .map_or(u.to_string(), |n| instance::display_of(n))
    };
    let Some((_, worst)) = late.first() else {
        return c(
            Level::Ok,
            "last online",
            "every runner has been online within the last 10 days (a runner on standby for 7 days is given a turn)",
        );
    };
    let list = late
        .iter()
        .map(|(u, d)| format!("{} ({d} days)", shown(u)))
        .collect::<Vec<_>>()
        .join(", ");
    c(
        if *worst >= FAIL_DAYS {
            Level::Fail
        } else {
            Level::Warn
        },
        "last online",
        format!(
            "{list} offline; GitHub removes a runner after 14 days without a connection. runyard-master gives such a runner a seat once another is idle; `runyard start` brings it online now"
        ),
    )
}

fn check_runner_package(host: &Host) -> Check {
    let dir = host.p(sys::DIST);
    let found: Vec<String> = std::fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("actions-runner-linux-x64-") && n.ends_with(".tar.gz"))
                .collect()
        })
        .unwrap_or_default();
    if found.is_empty() {
        c(
            Level::Fail,
            "package",
            format!(
                "no actions-runner tarball in {}; reinstall it from your machine: {}",
                sys::DIST,
                crate::host::on_machine("init")
            ),
        )
    } else {
        c(
            Level::Ok,
            "package",
            format!(
                "{} in {} (new runners unpack it)",
                found.join(", "),
                sys::DIST
            ),
        )
    }
}

/// Things that tools create in a home directory when run without a scratch setup.
pub const LEFTOVERS: &[&str] = &[
    ".julia",
    ".juliaup",
    ".cargo",
    ".rustup",
    ".cache",
    ".npm",
    ".m2",
    ".gradle",
    "go",
    ".conda",
    ".pyenv",
    ".local/lib",
    ".local/share/virtualenvs",
    ".nuget",
    ".dotnet",
];

/// Entries smaller than this are not reported.
pub const LEFTOVER_MIN_BYTES: u64 = 1 << 20;

/// Users in the sudo or admin group, with their home directories (from the files under the root).
pub fn admin_users(host: &Host) -> Vec<(String, PathBuf)> {
    let group = fs::read_to_string(host.p("/etc/group")).unwrap_or_default();
    let mut names: Vec<String> = group
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            match f.as_slice() {
                [g, _, _, members] if *g == "sudo" || *g == "admin" => Some(members.to_string()),
                _ => None,
            }
        })
        .flat_map(|m| m.split(',').map(str::to_string).collect::<Vec<_>>())
        .filter(|n| !n.is_empty())
        .collect();
    names.sort();
    names.dedup();
    let passwd = fs::read_to_string(host.p("/etc/passwd")).unwrap_or_default();
    names
        .into_iter()
        .filter_map(|n| {
            passwd.lines().find_map(|l| {
                let f: Vec<&str> = l.split(':').collect();
                match f.as_slice() {
                    [user, _, _, _, _, home, ..] if *user == n => {
                        Some((n.clone(), PathBuf::from(home)))
                    }
                    _ => None,
                }
            })
        })
        .collect()
}

fn mib(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GiB", sys::gib(bytes))
    } else {
        format!("{:.0} MiB", bytes as f64 / 1048576.0)
    }
}

fn check_admin_homes(host: &Host) -> Vec<Check> {
    let users = admin_users(host);
    if users.is_empty() {
        return vec![c(
            Level::Unknown,
            "admin home",
            "could not determine the admin users (no members of sudo or admin in /etc/group)",
        )];
    }
    users
        .into_iter()
        .map(|(user, home)| {
            let name = format!("admin home {user}");
            let dir = host.p(&home);
            if fs::read_dir(&dir).is_err() {
                return c(Level::Unknown, &name, format!("could not determine: cannot read {} (run with sudo)", home.display()));
            }
            // Ignore near-empty entries: the system itself creates e.g. ~/.cache/motd.legal-displayed.
            let found: Vec<String> = LEFTOVERS
                .iter()
                .filter(|l| fs::symlink_metadata(dir.join(l)).is_ok())
                .map(|l| (l, crate::cli::scratch::tree_size(&dir.join(l))))
                .filter(|(_, size)| *size >= LEFTOVER_MIN_BYTES)
                .map(|(l, size)| format!("~/{l} ({})", mib(size)))
                .collect();
            if found.is_empty() {
                c(Level::Ok, &name, format!("no tool caches of 1 MiB or more in {}", home.display()))
            } else {
                c(Level::Warn, &name, format!(
                    "left in {}: {}; delete them if they were not meant to stay, and use `runyard scratch` for experiments",
                    home.display(), found.join(", ")
                ))
            }
        })
        .collect()
}

fn check_stale_scratch(host: &Host) -> Check {
    let mut found = vec![];
    for base in ["/var/tmp", "/tmp"] {
        for d in crate::cli::scratch::stale_dirs(&host.p(base), None) {
            found.push(format!(
                "{} ({})",
                d.display(),
                mib(crate::cli::scratch::tree_size(&d))
            ));
        }
    }
    if found.is_empty() {
        c(Level::Ok, "scratch", "no leftover scratch directories")
    } else {
        c(
            Level::Warn,
            "scratch",
            format!(
                "left by ended sessions: {}; the next `runyard scratch` of their owner removes them",
                found.join(", ")
            ),
        )
    }
}

pub fn disk_level(free: u64, min_gib: u64) -> Level {
    let min = min_gib << 30;
    if free < min {
        Level::Fail
    } else if free < 2 * min {
        Level::Warn
    } else {
        Level::Ok
    }
}

fn check_disk(host: &Host, conf: &sys::Conf) -> Check {
    let root = conf.runner_root();
    let mut path = host.p(&root);
    if !path.exists() {
        path = host.root.clone();
    }
    match sys::disk_space(&path) {
        None => c(
            Level::Unknown,
            "disk",
            format!("could not determine free space under {root}"),
        ),
        Some((free, total)) => {
            let min = conf.min_free_gib(Some(total));
            let level = disk_level(free, min);
            let note = match level {
                Level::Fail => "; jobs will refuse to start",
                Level::Warn => "; less than twice the minimum",
                _ => "",
            };
            c(
                level,
                "disk",
                format!(
                    "{:.1} GiB free of {:.1} GiB under {root} (minimum for jobs: {min} GiB{}){note}",
                    sys::gib(free),
                    sys::gib(total),
                    if conf.min_free_is_auto() {
                        ", min-free-gib auto: a tenth of the disk"
                    } else {
                        ""
                    }
                ),
            )
        }
    }
}

fn check_memory(host: &Host) -> Check {
    match fs::read_to_string(host.p("/proc/meminfo"))
        .ok()
        .and_then(|t| sys::parse_meminfo(&t))
    {
        None => c(
            Level::Unknown,
            "memory",
            "could not determine (cannot read /proc/meminfo)",
        ),
        Some((avail, total)) => {
            let level = if avail * 10 < total {
                Level::Warn
            } else {
                Level::Ok
            };
            c(
                level,
                "memory",
                format!(
                    "{:.1} GiB available of {:.1} GiB",
                    sys::gib(avail),
                    sys::gib(total)
                ),
            )
        }
    }
}

/// Highest CPU temperature in degrees Celsius, from hwmon (coretemp) or thermal zones (x86_pkg_temp).
pub fn cpu_temperature(host: &Host) -> Option<(f64, String)> {
    let mut best: Option<(f64, String)> = None;
    let mut consider = |milli: Option<i64>, src: String| {
        if let Some(m) = milli {
            let t = m as f64 / 1000.0;
            if best.as_ref().is_none_or(|(b, _)| t > *b) {
                best = Some((t, src));
            }
        }
    };
    let read_i64 = |p: &Path| {
        fs::read_to_string(p)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
    };
    if let Ok(dirs) = fs::read_dir(host.p("/sys/class/hwmon")) {
        for d in dirs.flatten() {
            let name = fs::read_to_string(d.path().join("name")).unwrap_or_default();
            if name.trim() != "coretemp" {
                continue;
            }
            if let Ok(files) = fs::read_dir(d.path()) {
                for f in files.flatten() {
                    let fname = f.file_name().to_string_lossy().into_owned();
                    if fname.starts_with("temp") && fname.ends_with("_input") {
                        consider(read_i64(&f.path()), "coretemp".into());
                    }
                }
            }
        }
    }
    if let Ok(zones) = fs::read_dir(host.p("/sys/class/thermal")) {
        for z in zones.flatten() {
            let ty = fs::read_to_string(z.path().join("type")).unwrap_or_default();
            if ty.trim() == "x86_pkg_temp" {
                consider(read_i64(&z.path().join("temp")), "x86_pkg_temp".into());
            }
        }
    }
    best
}

pub fn temperature_level(t: f64) -> Level {
    if t >= 95.0 {
        Level::Fail
    } else if t >= 85.0 {
        Level::Warn
    } else {
        Level::Ok
    }
}

fn check_temperature(host: &Host) -> Check {
    match cpu_temperature(host) {
        None => c(
            Level::Unknown,
            "temperature",
            "could not determine (no coretemp or x86_pkg_temp sensor found)",
        ),
        Some((t, src)) => {
            let level = temperature_level(t);
            let note = match level {
                Level::Fail => "; check cooling now",
                Level::Warn => "; high, check airflow",
                _ => "",
            };
            let _ = src;
            c(level, "temperature", format!("CPU {t:.0} C{note}"))
        }
    }
}

/// The link of the default route. Wi-Fi works (runyard retries what a dropped link breaks), but
/// a wired link is steadier, so it stays a warning for as long as the host is on Wi-Fi: there is
/// no setting that silences it.
fn check_link(host: &Host) -> Check {
    if !sys::have("ip") {
        return c(
            Level::Unknown,
            "network link",
            "could not determine: ip is not installed",
        );
    }
    let routes = sys::capture("ip", &["-j", "route", "show", "default"]).stdout;
    link_verdict(&routes, |dev| {
        host.p(format!("/sys/class/net/{dev}/wireless")).exists()
            || host.p(format!("/sys/class/net/{dev}/phy80211")).exists()
    })
}

fn link_verdict(route_json: &str, wireless: impl Fn(&str) -> bool) -> Check {
    let name = "network link";
    let v: serde_json::Value = serde_json::from_str(route_json).unwrap_or_default();
    let devs: Vec<String> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some(r.get("dev")?.as_str()?.to_string()))
        .collect();
    let Some(dev) = devs.first() else {
        return c(
            Level::Warn,
            name,
            "no default route, so jobs cannot reach GitHub",
        );
    };
    if wireless(dev) {
        c(
            Level::Warn,
            name,
            format!(
                "the default route goes over Wi-Fi ({dev}); runners and jobs work, but a dropped link breaks running jobs' downloads and the runners' connections to GitHub. A wired link is recommended"
            ),
        )
    } else {
        c(
            Level::Ok,
            name,
            format!("default route over {dev}, not Wi-Fi"),
        )
    }
}

fn check_network() -> Vec<Check> {
    let mut out = vec![];
    for host in [
        "github.com",
        "api.github.com",
        "pipelines.actions.githubusercontent.com",
    ] {
        let name = format!("network {host}");
        let addrs = match (host, 443).to_socket_addrs() {
            Ok(a) => a.collect::<Vec<_>>(),
            Err(e) => {
                out.push(c(Level::Fail, &name, format!("DNS lookup failed: {e}")));
                continue;
            }
        };
        let ok = addrs
            .iter()
            .any(|a| TcpStream::connect_timeout(a, Duration::from_secs(5)).is_ok());
        out.push(if ok {
            c(Level::Ok, &name, "resolved and TCP port 443 reachable")
        } else {
            c(
                Level::Fail,
                &name,
                "resolved, but TCP port 443 not reachable within 5 s",
            )
        });
    }
    if sys::have("curl") {
        let (ran, code, remaining, err) = crate::cli::visibility::get("https://api.github.com/");
        out.push(if ran && code == "200" {
            c(
                Level::Ok,
                "network https",
                "https://api.github.com/ answered 200",
            )
        } else if ran && crate::cli::visibility::rate_limited(&code, &remaining) {
            c(
                Level::Ok,
                "network https",
                format!(
                    "https://api.github.com/ answered (HTTP {code}: {})",
                    crate::cli::visibility::RATE_LIMITED
                ),
            )
        } else {
            c(
                Level::Fail,
                "network https",
                format!("https://api.github.com/ failed (status '{code}', {err})"),
            )
        });
    } else {
        out.push(c(
            Level::Unknown,
            "network https",
            "could not determine: curl is not installed",
        ));
    }
    out
}

fn check_time_sync(offline: bool) -> Vec<Check> {
    let mut out = vec![];
    match crate::host::clock::state() {
        Err(e) => out.push(c(
            Level::Unknown,
            "time",
            format!("could not determine: {e}"),
        )),
        Ok(st) => {
            let tz = &st.timezone;
            out.push(match (st.synchronized, st.ntp_on) {
                (Some(true), _) => c(Level::Ok, "time", format!("clock synchronized; time zone {tz}")),
                (Some(false), Some(false)) => c(
                    Level::Fail,
                    "time",
                    format!("clock not synchronized and network time is off (time zone {tz}); {}", crate::host::clock::FIX),
                ),
                (Some(false), _) => c(
                    Level::Fail,
                    "time",
                    match crate::host::clock::nts_hint_here() {
                        Some(why) => format!(
                            "clock not synchronized although network time is on (time zone {tz}); {why}"
                        ),
                        None => format!(
                            "clock not synchronized although network time is on (time zone {tz}); the network may block NTP (UDP 123) or NTS (TCP 4460)"
                        ),
                    },
                ),
                (None, _) => c(Level::Unknown, "time", "could not determine NTP state"),
            });
            if st.local_rtc == Some(true) {
                out.push(c(
                    Level::Warn,
                    "hardware clock",
                    "kept in local time (left over from Windows); every boot starts hours off until NTP corrects it; run: sudo timedatectl set-local-rtc 0",
                ));
            }
        }
    }
    let unsynced_idx = out
        .iter()
        .position(|x| x.name == "time" && x.level == Level::Fail);
    if offline {
        out.push(c(Level::Skip, "clock vs GitHub", "skipped (--offline)"));
    } else {
        out.push(match crate::host::clock::skew_against_github() {
            Ok(s) if s.abs() <= crate::host::clock::MAX_SKEW_SECS => c(
                Level::Ok,
                "clock vs GitHub",
                crate::host::clock::describe_skew(s),
            ),
            Ok(s) => c(
                Level::Fail,
                "clock vs GitHub",
                format!(
                    "{}; GitHub rejects the runners' sign-in with such a clock; {}",
                    crate::host::clock::describe_skew(s),
                    crate::host::clock::FIX
                ),
            ),
            Err(e) => c(
                Level::Unknown,
                "clock vs GitHub",
                format!("could not determine: {e}"),
            ),
        });
        // NTP blocked but the clock is right (kept by runyard-clock.timer): a known state, not a failure.
        let skew_ok = out.last().is_some_and(|x| x.level == Level::Ok);
        if let (Some(x), true) = (unsynced_idx.and_then(|i| out.get_mut(i)), skew_ok) {
            x.level = Level::Warn;
            x.detail.push_str(
                "; the clock itself is right (see clock vs GitHub), kept by the HTTPS fallback of runyard-clock.timer",
            );
        }
    }
    out
}

/// Everything on this host against what is expected (host/observe/inventory.rs): the processes,
/// sudo rules, shared temporary files and journal writers, and everything runyard left (units,
/// users, runner directories, namespaces, links, names in its places: host/observe/footprint.rs).
/// What the lists do not name is unknown (WARN), what crosses a boundary fails, and what appeared
/// since the last hourly look or keeps growing is reported too.
fn check_inventory(host: &Host, conf: &sys::Conf) -> Check {
    use runyard_scheduler::inventory::Class;
    let name = "unexpected";
    let (fail, warn, lines) = if host.is_fake() {
        // a test root: only what runyard left in files (no processes, units or journal here)
        let f = crate::host::observe::footprint::look(host, conf);
        (
            f.iter().any(|f| f.class == Class::Unexpected),
            !f.is_empty(),
            f.into_iter().map(|f| f.why).collect::<Vec<_>>(),
        )
    } else {
        crate::host::observe::inventory::report(
            conf,
            &crate::host::Paths::get().var_lib,
            crate::host::master::demand::now_epoch(),
        )
    };
    if lines.is_empty() {
        return c(
            Level::Ok,
            name,
            "every process, sudo rule, shared temporary file and journal writer is one this host is expected to have, and everything named as runyard's is accounted for by a runner record or a kept release; nothing new or growing since the hourly looks",
        );
    }
    let level = if fail {
        Level::Fail
    } else if warn {
        Level::Warn
    } else {
        Level::Ok
    };
    c(level, name, lines.join("; "))
}

/// Services a runner host does not need (runyard_scheduler::inventory::UNNEEDED_SERVICES) that
/// run here and are not declared: named with the command that turns each off. runyard never
/// stops an OS service itself.
fn check_unneeded_services(host: &Host, conf: &sys::Conf) -> Check {
    use runyard_scheduler::inventory::{UNNEEDED_SERVICES, unneeded};
    let name = "unneeded services";
    if host.is_fake() {
        return c(Level::Skip, name, "not looked at (a test root)");
    }
    let active = UNNEEDED_SERVICES
        .iter()
        .map(|(n, _)| n.to_string())
        .filter(|n| sys::capture("systemctl", &["is-active", "-q", &format!("{n}.service")]).ok)
        .collect();
    let declared = conf
        .values
        .get("RUNYARD_EXPECTED_SERVICES")
        .and_then(|v| crate::host::observe::inventory::parse_expected(v).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.name)
        .collect();
    let snaps: Vec<String> = fs::read_dir("/var/lib/snapd/snaps")
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    let n = n.strip_suffix(".snap")?;
                    // name_revision.snap
                    Some(n.rsplit_once('_').map_or(n, |(a, _)| a).to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    let found = unneeded(&active, &snaps, &declared);
    if found.is_empty() {
        return c(
            Level::Ok,
            name,
            "none of the services a runner host does not need is running (or each is declared)",
        );
    }
    let units: Vec<String> = found.iter().map(|(n, _)| format!("{n}.service")).collect();
    c(
        Level::Warn,
        name,
        format!(
            "running, though a runner host does not need them: {}. Each is a root process that only adds to what can go wrong; runyard leaves them alone. To turn them off: sudo systemctl disable --now {}; to keep one, declare it: expected-services NAME:reason",
            found
                .iter()
                .map(|(n, w)| format!("{n} ({w})"))
                .collect::<Vec<_>>()
                .join(", "),
            units.join(" ")
        ),
    )
}

/// Updates waiting: apt's (and how many are security updates), shown for information; WARN when
/// OS maintenance has not succeeded for 7 days, or security updates have waited a week.
/// Firmware is left to the administrator (fwupdmgr update, with someone at the machine).
fn check_pending_updates(host: &Host, conf: &sys::Conf) -> Check {
    let name = "pending updates";
    if host.is_fake() {
        return c(Level::Skip, name, "not looked at (a test root)");
    }
    let p = crate::host::Paths::get();
    let now = crate::host::master::demand::now_epoch();
    let mut parts = vec![];
    let mut level = Level::Ok;
    match crate::host::observe::inventory::apt_updates() {
        Some((0, _)) => parts.push("apt: none".to_string()),
        Some((n, s)) => parts.push(format!("apt: {n}, of which {s} security")),
        None => parts.push("apt: could not ask (update-notifier's apt-check)".to_string()),
    }
    if crate::host::observe::inventory::security_pending_for_a_week(&p.var_lib, now) {
        level = Level::Warn;
        parts.push(
            "security updates have waited for a week: unattended-upgrades may be failing (journalctl -u unattended-upgrades)"
                .into(),
        );
    }
    let enabled = crate::host::update::osupdate::plan(conf, &crate::cli::status::hostname(host))
        .is_ok_and(|pl| pl.enabled);
    if enabled {
        match crate::host::update::osupdate::last_ok(&p) {
            Some(t) if now - t > 7 * 86400 => {
                level = Level::Warn;
                parts.push(format!(
                    "OS maintenance last succeeded {} days ago",
                    (now - t) / 86400
                ));
            }
            None if crate::host::update::osupdate::last(&p).is_some() => {
                level = Level::Warn;
                parts.push("OS maintenance has not succeeded yet".into());
            }
            _ => {}
        }
    }
    c(level, name, parts.join("; "))
}

fn check_reboot(host: &Host) -> Check {
    let p = host.p("/var/run/reboot-required");
    if p.exists() {
        let pkgs = fs::read_to_string(host.p("/var/run/reboot-required.pkgs")).unwrap_or_default();
        let pkgs: Vec<&str> = pkgs.split_whitespace().collect();
        c(
            Level::Warn,
            "reboot",
            format!(
                "a reboot is required to finish updates ({}); OS maintenance does it in its next window, drained (or now: {})",
                if pkgs.is_empty() {
                    "packages unknown".to_string()
                } else {
                    pkgs.join(", ")
                },
                crate::host::fix_cmd("os-update")
            ),
        )
    } else {
        c(Level::Ok, "reboot", "no reboot required")
    }
}

fn check_auto_upgrades(host: &Host) -> Check {
    match fs::read_to_string(host.p("/etc/apt/apt.conf.d/20auto-upgrades")) {
        Err(_) => c(
            Level::Warn,
            "unattended-upgrades",
            "/etc/apt/apt.conf.d/20auto-upgrades missing; security updates may not be applied",
        ),
        Ok(t)
            if t.lines()
                .any(|l| l.contains("Unattended-Upgrade") && l.contains("\"1\"")) =>
        {
            c(Level::Ok, "unattended-upgrades", "enabled")
        }
        Ok(_) => c(
            Level::Warn,
            "unattended-upgrades",
            "not enabled in 20auto-upgrades",
        ),
    }
}

fn check_unit_active(unit: &str, name: &str) -> Check {
    let o = sys::capture("systemctl", &["is-active", unit]);
    let state = o.stdout.trim();
    if state == "active" {
        c(Level::Ok, name, format!("{unit} active"))
    } else if state.is_empty() {
        c(
            Level::Unknown,
            name,
            format!(
                "could not determine the state of {unit}: {}",
                o.stderr.trim()
            ),
        )
    } else {
        c(Level::Warn, name, format!("{unit} is {state}"))
    }
}

/// The runner's sign-in files. A power cut or a full disk can leave one empty or cut short; the
/// runner then cannot sign in, and only registering it again repairs that.
fn check_credentials(i: &Instance, name: &str) -> Check {
    for f in [".credentials", ".credentials_rsaparams"] {
        let p = i.home.join("actions-runner").join(f);
        match crate::instance::read_untrusted(&p, 1 << 20).map(String::into_bytes) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return c(
                    Level::Unknown,
                    name,
                    format!("could not read {f} ({e}); run doctor with sudo"),
                );
            }
            Err(e) => {
                return c(
                    Level::Fail,
                    name,
                    format!(
                        "sign-in file {f} is missing ({e}); register again: {}",
                        crate::host::fix_cmd(&format!("add {} --reregister", i.target_arg()))
                    ),
                );
            }
            Ok(b) => {
                let text = String::from_utf8_lossy(&b);
                let text = text.trim_start_matches('\u{feff}');
                if serde_json::from_str::<serde_json::Value>(text).is_err() {
                    return c(
                        Level::Fail,
                        name,
                        format!(
                            "sign-in file {f} is damaged ({} bytes, not valid JSON); register again: {}",
                            b.len(),
                            crate::host::fix_cmd(&format!("add {} --reregister", i.target_arg()))
                        ),
                    );
                }
            }
        }
    }
    c(Level::Ok, name, "sign-in files present and well-formed")
}

fn check_instance(host: &Host, i: &Instance, offline: bool) -> Vec<Check> {
    let name = format!("runner {}", i.display_name());
    let mut out = vec![];
    if crate::cli::status::is_removed(i) {
        // What `remove` without --purge leaves: not a fault, but disk space and a user to delete.
        out.push(c(
            Level::Warn,
            &name,
            format!(
                "removed (not registered, no service); its user {} and its files remain. Delete them with: {}",
                i.user(),
                crate::host::fix_cmd(&format!("remove {} --purge", i.name))
            ),
        ));
        return out;
    }
    match &i.registration {
        Ok(r) => out.push(c(
            Level::Ok,
            &name,
            format!("registered to {} as {}", i.target_display(), r.runner_name),
        )),
        Err(e) if e.contains("permission") => {
            out.push(c(
                Level::Unknown,
                &name,
                format!("could not determine registration: {e}"),
            ));
            return out;
        }
        Err(e) => out.push(c(Level::Fail, &name, e.clone())),
    }
    match &i.unit {
        None => out.push(c(
            Level::Fail,
            &name,
            format!("service not installed; {}", crate::cli::admin::no_service_hint(i)),
        )),
        Some(unit) => match instance::service_state(unit) {
            Ok(s) if s.frozen() => out.push(c(
                Level::Fail,
                &name,
                format!(
                    "service {unit} is {} ({}) but {}: the runner looks online to GitHub and takes no job, and a job sent to it waits; thaw it with: {}",
                    s.active,
                    s.sub,
                    s.freezer,
                    crate::host::fix_cmd(&format!("start {}", i.name))
                ),
            )),
            Ok(s) if s.active == "active" => out.push(c(
                Level::Ok,
                &name,
                format!("service {unit} active ({})", s.sub),
            )),
            Ok(s) if s.between_jobs() => out.push(c(
                Level::Ok,
                &name,
                format!("service {unit} is between two jobs (a runner takes one job per start; the unit starts it again within seconds)"),
            )),
            Ok(s) if crate::cli::status::waiting_for_seat(host, unit, &s.active) => out.push(c(
                Level::Ok,
                &name,
                format!(
                    "service {unit} is {} ({}): on standby, offline on purpose, waiting for one of this host's seats (as many runners are online as jobs may run at once); runyard-master starts it when a seat is for it",
                    s.active, s.sub
                ),
            )),
            Ok(s) if instance::rejected_by_github(unit) => out.push(c(
                Level::Fail,
                &name,
                format!(
                    "service {unit} is {} ({}): the runner stopped because GitHub rejected its sign-in \
                     (\"registration has been deleted\"). runyard sync registers it again once GitHub no \
                     longer has it. A wrong clock causes this too (see the time checks): with the clock \
                     right, if sync finds it still on GitHub, start it with: {}",
                    s.active, s.sub, crate::host::fix_cmd(&format!("start {}", i.name))
                ),
            )),
            Ok(s) => out.push(c(
                Level::Fail,
                &name,
                format!(
                    "service {unit} is {} ({}); start it with: {}",
                    s.active, s.sub, crate::host::fix_cmd(&format!("start {}", i.name))
                ),
            )),
            Err(e) => out.push(c(
                Level::Unknown,
                &name,
                format!("could not determine service state: {e}"),
            )),
        },
    }
    if i.registration.is_ok() {
        out.push(check_credentials(i, &name));
    }
    if !offline
        && let Ok(r) = &i.registration
        && let Some((owner, repo)) = crate::cli::visibility::repo_of_url(&r.url)
    {
        use crate::cli::visibility::Visibility;
        out.push(match crate::cli::visibility::of_repo(&owner, &repo) {
            Visibility::NotPublic => c(Level::Ok, &name, format!("{owner}/{repo} is not public")),
            Visibility::Public => c(
                Level::Fail,
                &name,
                format!(
                    "{owner}/{repo} is public: a pull request from anyone's fork could run code on this host. Remove the runner (runyard remove {}) and delete the repository variable CI_RUNS_ON; public repositories use GitHub-hosted runners for free",
                    i.name
                ),
            ),
            Visibility::Unknown(why) => c(
                Level::Unknown,
                &name,
                format!("could not check whether {owner}/{repo} is public: {why}"),
            ),
        });
    }
    let env = crate::instance::read_untrusted(&i.home.join("actions-runner/.env"), 1 << 20)
        .unwrap_or_default();
    out.push(match crate::host::runner::listener::env_intact(&env) {
        Ok(()) => c(Level::Ok, &name, "actions-runner/.env is as registered (runyard's hooks)"),
        Err(e) => c(
            Level::Fail,
            &name,
            format!(
                "actions-runner/.env: {e}; the runner is not started. Register it again: {}, then runyard sync",
                crate::host::fix_cmd(&format!("remove {} --purge", i.name))
            ),
        ),
    });
    if !host.is_fake() {
        let o = sys::capture("id", &["-nG", &i.user()]);
        if o.ok {
            let groups: Vec<&str> = o.stdout.split_whitespace().collect();
            out.push(
                if groups
                    .iter()
                    .any(|g| ["sudo", "admin", "wheel", "docker"].contains(g))
                {
                    c(
                        Level::Fail,
                        &name,
                        format!(
                            "{} is in a privileged group ({})",
                            i.user(),
                            groups.join(" ")
                        ),
                    )
                } else {
                    c(Level::Ok, &name, format!("{} has no sudo", i.user()))
                },
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn wifi_is_a_warning_and_a_wired_link_is_ok() {
        let r = r#"[{"dst":"default","gateway":"192.0.2.1","dev":"wlan0"}]"#;
        let w = super::link_verdict(r, |d| d == "wlan0");
        assert!(matches!(w.level, super::Level::Warn), "{}", w.detail);
        assert!(
            w.detail.contains("Wi-Fi (wlan0)") && w.detail.contains("wired link is recommended")
        );
        let e = r#"[{"dst":"default","gateway":"192.0.2.1","dev":"eth0"}]"#;
        let o = super::link_verdict(e, |d| d == "wlan0");
        assert!(matches!(o.level, super::Level::Ok), "{}", o.detail);
        let n = super::link_verdict("[]", |_| false);
        assert!(matches!(n.level, super::Level::Warn));
    }

    use super::*;

    #[test]
    fn levels() {
        assert_eq!(disk_level(10 << 30, 20), Level::Fail);
        assert_eq!(disk_level(30 << 30, 20), Level::Warn);
        assert_eq!(disk_level(40 << 30, 20), Level::Ok);
        assert_eq!(temperature_level(50.0), Level::Ok);
        assert_eq!(temperature_level(85.0), Level::Warn);
        assert_eq!(temperature_level(99.0), Level::Fail);
    }
}
