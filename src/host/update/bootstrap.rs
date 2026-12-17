//! `runyard host bootstrap`: prepare the base of one machine; re-running is safe. Base apt
//! packages and the GitHub CLI, the clock (UTC, NTP, HTTPS fallback), / over the whole disk (LVM),
//! no console bell, actions/runner (verified against runner.lock) and its libraries,
//! unattended-upgrades without automatic reboots, and a new release of this program with its hook
//! and timer entry points.
//!
//! On a host with runners, the runners are drained before anything they use is replaced (see
//! drain.rs) and all enabled runners are started at the end, also when a step fails or the
//! program is interrupted. If runners do not start with the new release, the previous one is put
//! back. `runyard update` runs this as the transient unit runyard-update.

use crate::host::update::steps::{Step, Ui};
use crate::host::{
    Out, Paths, cmd, embedded, manifest, master::drain, retry, run_ok, runner::instances, say,
    update::release, update::timers,
};
use crate::sys;
use std::fs;
use std::path::Path;
use std::process::Command;

pub struct Opts {
    pub verbose: bool,
    pub force: bool,
    pub drain_timeout: u64,
}

const APT: &[&str] = &["-o", "DPkg::Lock::Timeout=600", "-o", "Acquire::Retries=5"];

fn apt(args: &[&str]) -> Command {
    let mut c = Command::new("apt-get");
    c.args(APT)
        .args(args)
        .env("DEBIAN_FRONTEND", "noninteractive")
        // needrestart lists the services that use replaced libraries, and restarts none: not the
        // runners, nor the services of whatever else runs on the host (as OS maintenance does).
        .env("NEEDRESTART_MODE", "l");
    c
}

/// `apt-get install`; when it fails, the package lists are read again and it runs once more (up to
/// three runs). An archive that replaces a package between the `update` and the `install` answers
/// 404 for the version the lists name, and only fresh lists name the new one.
fn apt_install(args: &[&str], s: &mut Step) -> Result<(), String> {
    let mut last = Ok(());
    for n in 1..=3 {
        last = run_ok(&mut apt(args), s);
        if last.is_ok() {
            break;
        }
        if n < 3 {
            s.note("apt could not install (its package lists may be older than the archive); reading the lists again, then trying once more");
            retry(3, 10.0, s, || apt(&["update"]))?;
        }
    }
    last
}

fn curl(args: &[&str]) -> Command {
    let mut c = Command::new("curl");
    c.args([
        "-fsSL",
        "--retry",
        "5",
        "--retry-delay",
        "5",
        "--retry-all-errors",
        "--connect-timeout",
        "20",
    ])
    .args(args);
    c
}

fn step_preflight(s: &mut Step) -> Result<(), String> {
    super::preflight::disk(&["/", "/var/tmp", "/opt", "/var/log"], s)?;
    super::preflight::network(&["github.com", "api.github.com"], s)?;
    super::preflight::dpkg(s)?;
    if crate::host::unattended_upgrade_running() {
        s.note("unattended-upgrades is installing updates; apt steps wait for it (up to 10 minutes each)");
    }
    s.note("disk, DNS and network, dpkg state");
    Ok(())
}

/// Before anything changes: what this version changes on the host by itself, and whether a
/// person has to change something first (host/upgrade.rs). If so, nothing is changed.
fn step_upgrade(s: &mut Step) -> Result<(), String> {
    let r = super::upgrade::check_host(&Paths::get(), None);
    for i in &r.auto {
        s.note(&format!("{}: {}", i.what, i.change));
    }
    if r.clear() {
        return Ok(());
    }
    Err(format!(
        "runyard {} cannot take this host over from {} without a change first: {}; nothing was changed",
        r.to,
        if r.from.is_empty() {
            "what is installed"
        } else {
            r.from.as_str()
        },
        r.blockers()
    ))
}

fn step_packages(s: &mut Step) -> Result<(), String> {
    let pkgs = embedded::packages();
    retry(3, 10.0, s, || apt(&["update"]))?;
    let mut args = vec!["install", "-y", "--no-install-recommends"];
    args.extend(pkgs.iter().copied());
    apt_install(&args, s)?;
    run_ok(&mut cmd("git", &["lfs", "install", "--system"]), s)?;
    s.note(&format!("{} packages from host/packages.txt", pkgs.len()));
    Ok(())
}

fn step_gh(s: &mut Step) -> Result<(), String> {
    let kr = Path::new("/etc/apt/keyrings/githubcli-archive-keyring.gpg");
    crate::host::mkdir_mode(Path::new("/etc/apt/keyrings"), 0o755).map_err(|e| e.to_string())?;
    // fetched every time: GitHub changes the key now and then, and apt refuses the source with
    // the old one (gh would stay as it is). A key that cannot be fetched keeps the one in place.
    let part = "/etc/apt/keyrings/githubcli-archive-keyring.gpg.part";
    let got = run_ok(
        &mut curl(&[
            "https://cli.github.com/packages/githubcli-archive-keyring.gpg",
            "-o",
            part,
        ]),
        s,
    );
    let have = fs::metadata(kr).map(|m| m.len()).unwrap_or(0) > 0;
    match got {
        Ok(()) if fs::metadata(part).map(|m| m.len()).unwrap_or(0) > 0 => {
            if fs::read(part).ok() != fs::read(kr).ok() {
                if have {
                    s.note("GitHub CLI's apt key changed: the new one is in place");
                }
                fs::rename(part, kr).map_err(|e| e.to_string())?;
                sys::capture("chmod", &["0644", &kr.display().to_string()]);
            } else {
                let _ = fs::remove_file(part);
            }
        }
        Ok(()) | Err(_) if have => {
            let _ = fs::remove_file(part);
            s.note("could not fetch GitHub CLI's apt key; the one in place is kept");
        }
        Ok(()) => return Err("GitHub CLI's apt key came empty".into()),
        Err(e) => return Err(e),
    }
    let arch = sys::capture("dpkg", &["--print-architecture"])
        .stdout
        .trim()
        .to_string();
    fs::write(
        "/etc/apt/sources.list.d/github-cli.list",
        format!(
            "deb [arch={arch} signed-by={}] https://cli.github.com/packages stable main\n",
            kr.display()
        ),
    )
    .map_err(|e| e.to_string())?;
    retry(3, 10.0, s, || apt(&["update"]))?;
    apt_install(&["install", "-y", "gh"], s)?;
    let v = sys::capture("gh", &["--version"]);
    s.note(v.stdout.lines().next().unwrap_or("gh"));
    Ok(())
}

/// The clock must be right: GitHub rejects a runner's sign-in when it is off. Machines that came
/// from Windows keep the hardware clock in local time, which puts Linux hours ahead at every boot.
fn step_clock(s: &mut Step) -> Result<(), String> {
    run_ok(&mut cmd("timedatectl", &["set-timezone", "UTC"]), s)?;
    run_ok(&mut cmd("timedatectl", &["set-local-rtc", "0"]), s)?;
    run_ok(&mut cmd("timedatectl", &["set-ntp", "true"]), s)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut last = crate::host::Lines::default();
    let _ = crate::host::run(Command::new(exe).args(["host", "clock"]), &mut last);
    for l in &last.0 {
        s.line(l);
    }
    let _ = sys::capture("hwclock", &["--systohc"]);
    s.note("time zone UTC, hardware clock in UTC, network time on");
    if let Some(l) = last.0.last() {
        s.note(l);
    }
    Ok(())
}

/// Give / the whole disk. The Ubuntu installer's default LVM layout leaves most of it unallocated.
fn step_disk(s: &mut Step) -> Result<(), String> {
    let src = sys::capture("findmnt", &["-no", "SOURCE", "/"])
        .stdout
        .trim()
        .to_string();
    if sys::capture("lvs", &[&src]).ok {
        let vg = sys::capture("lvs", &["--noheadings", "-o", "vg_name", &src])
            .stdout
            .trim()
            .to_string();
        let free: u64 = sys::capture(
            "vgs",
            &[
                "--noheadings",
                "--units",
                "b",
                "--nosuffix",
                "-o",
                "vg_free",
                &vg,
            ],
        )
        .stdout
        .trim()
        .parse()
        .unwrap_or(0);
        if free > 1 << 30 {
            run_ok(&mut cmd("lvextend", &["-r", "-l", "+100%FREE", &src]), s)?;
            s.note(&format!("extended / by {} GiB", free >> 30));
        } else {
            s.note("/ already uses the whole disk");
        }
    } else {
        s.note(&format!("/ is not on LVM ({src}); not resized"));
    }
    if let Some((free, total)) = sys::disk_space(Path::new("/")) {
        s.note(&format!(
            "{:.0} GiB free of {:.0} GiB",
            sys::gib(free),
            sys::gib(total)
        ));
    }
    Ok(())
}

/// No PC speaker beeps (machines sit in a shared room), and no readline bell.
fn step_bell(_s: &mut Step) -> Result<(), String> {
    crate::host::mkdir_mode(Path::new("/etc/modprobe.d"), 0o755).map_err(|e| e.to_string())?;
    fs::write("/etc/modprobe.d/nobeep.conf", "blacklist pcspkr\n").map_err(|e| e.to_string())?;
    let _ = sys::capture("modprobe", &["-r", "pcspkr"]);
    let inputrc = fs::read_to_string("/etc/inputrc").unwrap_or_default();
    if !inputrc.lines().any(|l| l == "set bell-style none") {
        let mut t = inputrc;
        if !t.is_empty() && !t.ends_with('\n') {
            t.push('\n');
        }
        t.push_str("set bell-style none\n");
        fs::write("/etc/inputrc", t).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn step_runner(s: &mut Step) -> Result<(), String> {
    let (version, sha) = embedded::runner_lock()?;
    crate::host::mkdir_mode(Path::new("/opt/runyard/dist"), 0o755).map_err(|e| e.to_string())?;
    let tarball = format!("/opt/runyard/dist/actions-runner-linux-x64-{version}.tar.gz");
    if !Path::new(&tarball).is_file() {
        let part = format!("{tarball}.part");
        let url = format!(
            "https://github.com/actions/runner/releases/download/v{version}/actions-runner-linux-x64-{version}.tar.gz"
        );
        run_ok(&mut curl(&["-o", &part, &url]), s)?;
        fs::rename(&part, &tarball).map_err(|e| e.to_string())?;
    }
    if let Err(e) = instances::verify_sha256(Path::new(&tarball), &sha) {
        let _ = fs::remove_file(&tarball);
        return Err(format!("{e}; deleted the download"));
    }
    sys::capture("chmod", &["0644", &tarball]);
    let deps = tempdir()?;
    let r = (|| {
        run_ok(&mut cmd("tar", &["-xzf", &tarball, "-C", &deps]), s)?;
        // The runner's own script picks package names (libicu etc.) for this Ubuntu release; it
        // prints "Unable to locate package" for names it tries that do not exist here. It calls
        // apt-get itself: make it wait for the dpkg lock too (unattended-upgrades).
        let conf = format!("{deps}/apt.conf");
        fs::write(
            &conf,
            "DPkg::Lock::Timeout \"600\";\nAcquire::Retries \"5\";\n",
        )
        .map_err(|e| e.to_string())?;
        let mut c = cmd("bash", &[&format!("{deps}/bin/installdependencies.sh")]);
        c.env("APT_CONFIG", &conf)
            .env("DEBIAN_FRONTEND", "noninteractive");
        run_ok(&mut c, s)
    })();
    let _ = fs::remove_dir_all(&deps);
    r?;
    s.note(&format!("actions/runner {version}, SHA-256 verified"));
    Ok(())
}

fn tempdir() -> Result<String, String> {
    let o = sys::capture("mktemp", &["-d", "/var/tmp/runyard-deps.XXXXXXXX"]);
    if o.ok {
        Ok(o.stdout.trim().to_string())
    } else {
        Err(format!("mktemp failed: {}", o.stderr.trim()))
    }
}

/// Security updates daily (unattended-upgrades), never with an automatic reboot; and needrestart
/// never restarts a runner service (that would cancel its job). Reboots happen in OS maintenance,
/// drained.
fn step_upgrades(s: &mut Step) -> Result<(), String> {
    run_ok(
        &mut cmd(
            "dpkg-reconfigure",
            &["-f", "noninteractive", "unattended-upgrades"],
        ),
        s,
    )?;
    crate::host::write_atomic(
        Path::new("/etc/apt/apt.conf.d/52runyard-unattended-upgrades"),
        embedded::UNATTENDED_CONF.as_bytes(),
        0o644,
    )
    .map_err(|e| e.to_string())?;
    crate::host::mkdir_mode(Path::new("/etc/needrestart/conf.d"), 0o755)
        .map_err(|e| e.to_string())?;
    crate::host::write_atomic(
        Path::new("/etc/needrestart/conf.d/runyard.conf"),
        embedded::NEEDRESTART_CONF.as_bytes(),
        0o644,
    )
    .map_err(|e| e.to_string())?;
    s.note("security updates daily; no automatic reboot; needrestart leaves runner services alone");
    Ok(())
}

struct State {
    staged: Option<String>,
    switched: bool,
}

fn files_commit(p: &Paths, id: &str, st: &mut State, s: &mut Step) -> Result<(), String> {
    if !p.opt.join("releases").join(id).join("units").is_dir() {
        return Err(format!("release {id} has no unit files"));
    }
    let said = release::switch(p, id)?;
    st.switched = true;
    // what the release before placed and this one does not: turned off and removed
    for l in said {
        s.note(&l);
    }
    run_ok(&mut cmd("systemctl", &["daemon-reload"]), s)?;
    // runyard-scout loads the read tokens from this directory (LoadCredential=), and systemd
    // does not start a unit whose credential path is missing: a host given no token yet has none
    let tokens = crate::host::master::demand::tokens_dir();
    crate::host::mkdir_mode(&tokens, 0o700)
        .map_err(|e| format!("cannot make {}: {e}", tokens.display()))?;
    enable_timers(s)
}

/// Turn on the units of manifest::ENABLED: the timers now (runyard-clock.timer's first run is at
/// boot, OnBootSec=0, so it runs at once), and the resident services restarted so that they run the program
/// of the new release, runyard-master last (it gives no seat without runyard-scout's and
/// runyard-observe's looks, and changes nothing while an update runs: it sees the drain state).
fn enable_timers(s: &mut dyn Out) -> Result<(), String> {
    for u in manifest::ENABLED {
        if u.ends_with(".timer") {
            run_ok(&mut cmd("systemctl", &["enable", "--now", u]), s)?;
        } else {
            run_ok(&mut cmd("systemctl", &["enable", u]), s)?;
            run_ok(&mut cmd("systemctl", &["restart", u]), s)?;
        }
    }
    Ok(())
}

/// After a rollback from release `left`: the units of the release in use are put back and what
/// only `left` placed is turned off and removed (manifest.rs). For a release from before
/// manifests: a timer or service whose entry point it does not have would fail at every run, so
/// it is turned off until an update brings it.
pub fn units_match_release(p: &Paths, left: Option<&str>, out: &mut dyn Out) {
    if let Some(cur) = release::current(p)
        && let Some(to) = manifest::of_release(p, &cur)
    {
        match manifest::install_units(p, &cur) {
            Ok(_) => {}
            Err(e) => out.line(&format!(
                "could not put back the units of release {cur}: {e}"
            )),
        }
        if let Some(from) = left.and_then(|l| manifest::of_release(p, l)) {
            for l in manifest::retire(p, &from, &to) {
                out.line(&l);
            }
            let _ = sys::capture("systemctl", &["daemon-reload"]);
            // what the release left had removed: on again
            for u in to.enabled.iter().filter(|u| !from.units.contains(u)) {
                if !sys::capture("systemctl", &["enable", "--now", u]).ok {
                    out.line(&format!("systemctl enable --now {u} failed"));
                }
            }
        }
    }
    for (timer, script) in embedded::TIMERS {
        if !p.opt.join("maintenance").join(script).is_file()
            && sys::capture("systemctl", &["disable", "--now", timer]).ok
        {
            out.line(&format!(
                "turned off {timer}: the release in use has no {script}"
            ));
        }
    }
}

/// Settings a file written by an earlier version may hold: retired ones are removed
/// (config::RETIRED); renamed ones take their new name, with their value (config::RENAMED).
pub fn migrate_conf(p: &Paths, s: &mut dyn Out) {
    let Ok(text) = std::fs::read_to_string(&p.conf) else {
        return;
    };
    let new = migrated(&text, s);
    if new != text {
        let _ = crate::config::write_atomic(&p.conf, &new);
    }
}

/// The settings file `text` as this version writes it (see [`migrate_conf`]).
pub fn migrated(text: &str, s: &mut dyn Out) -> String {
    let conf = sys::Conf::parse(text);
    let mut new = text.to_string();
    for (old, old_var, name, var, _) in crate::config::RENAMED {
        let Some(v) = conf.values.get(*old_var) else {
            continue;
        };
        new = crate::config::without(&new, old_var);
        if !conf.values.contains_key(*var) {
            new = crate::config::edit(&new, var, v);
        }
        s.note(&format!("renamed the setting {old} to {name} ({v})"));
    }
    for (name, var, why) in crate::config::RETIRED {
        if conf.values.contains_key(*var) {
            new = crate::config::without(&new, var);
            s.note(&format!("removed the setting {name}: {why}"));
        }
    }
    new
}

fn step_files(p: &Paths, st: &mut State, s: &mut Step) -> Result<(), String> {
    if crate::host::test_env("RUNYARD_TEST_FAKE_FILES").is_some() {
        let secs = crate::host::secs_or("RUNYARD_TEST_FAKE_FILES", 0.0);
        return if crate::host::nap(secs) {
            Ok(())
        } else {
            Err("interrupted".into())
        };
    }
    for d in [
        Path::new("/etc/runyard"),
        p.records.as_path(),
        p.var_lib.as_path(),
    ] {
        crate::host::mkdir_mode(d, 0o755).map_err(|e| e.to_string())?;
    }
    if !p.conf.exists() {
        crate::host::write_atomic(&p.conf, embedded::DEFAULT_CONF.as_bytes(), 0o644)
            .map_err(|e| e.to_string())?;
    } else {
        migrate_conf(p, s);
    }
    let id = st.staged.clone().ok_or("nothing staged")?;
    if let Err(e) = files_commit(p, &id, st, s) {
        s.line(&format!("installing release {id} failed: {e}"));
        if st.switched
            && let Ok((prev, said)) = release::rollback(p)
        {
            for l in said {
                s.line(&l);
            }
            let _ = sys::capture("systemctl", &["daemon-reload"]);
            st.switched = false;
            units_match_release(p, Some(&id), s);
            s.line(&format!(
                "switched back to release {prev}; the host runs the files it ran before"
            ));
        }
        return Err(e);
    }
    for l in release::prune(p) {
        s.note(&l);
    }
    s.note(&format!(
        "release {id} in use: runyard, hooks, maintenance timers and runner service drop-ins"
    ));
    if let Some(prev) = release::previous(p, None) {
        s.note(&format!("previous release kept for rollback: {prev}"));
    }
    Ok(())
}

/// Start every runner. If one does not come up with the files just installed, go back to the
/// previous release and start them again: runners that run with the old files beat runners that
/// do not run. If the same runners fail with the old files too, the cause is not this update
/// (clock, registration): keep the update and report them.
fn step_restore(p: &Paths, st: &mut State, s: &mut Step) -> Result<(), String> {
    let bad_new = match drain::restore(p, s) {
        Ok(()) => return Ok(()),
        Err(b) => b,
    };
    if !st.switched {
        return Err(format!("not running: {}", bad_new.join(" ")));
    }
    let new = release::current(p).ok_or("no current release")?;
    let (prev, said) = release::rollback(p)?;
    for l in said {
        s.line(&l);
    }
    let _ = sys::capture("systemctl", &["daemon-reload"]);
    st.switched = false;
    units_match_release(p, Some(&new), s);
    s.line(&format!(
        "a runner did not start with the new files; trying the previous release {prev}"
    ));
    let bad_old = match drain::restore(p, s) {
        Ok(()) => {
            s.line("the runners run with the previous release. The update was NOT applied; see the journal lines named above");
            return Err("runners did not start with the new release; rolled back".into());
        }
        Err(b) => b,
    };
    if bad_new.iter().all(|u| bad_old.contains(u)) {
        if let Ok(said) = release::switch(p, &new) {
            for l in said {
                s.line(&l);
            }
        }
        let _ = sys::capture("systemctl", &["daemon-reload"]);
        let _ = enable_timers(&mut crate::host::Lines::default());
        let _ = drain::restore(p, &mut crate::host::Lines::default());
        s.line(&format!(
            "these runners do not start with the previous release either, so the update is kept: {}",
            bad_old.join(" ")
        ));
        s.line("see runyard doctor and journalctl -u <unit> for why they do not start");
        s.note(&format!(
            "kept release {new}; not running with either release: {}",
            bad_old.join(" ")
        ));
        return Ok(());
    }
    Err(format!("not running: {}", bad_old.join(" ")))
}

/// What every guarded run (bootstrap, OS maintenance) does at its end, however it ends: say what
/// interrupted it, bring the runners back if a drain stopped them, record the exit code.
pub fn finish(p: &Paths, ui: &mut Ui, rc: i32, result: Option<&Path>, what: &str) -> i32 {
    let sig = crate::host::interrupted();
    if let Some(sig) = sig {
        ui.both("");
        let during = ui
            .current
            .clone()
            .map(|s| format!(" during: {s}"))
            .unwrap_or_default();
        ui.both(&format!(
            "interrupted by SIG{}{during}; nothing more is changed",
            crate::host::signal_name(sig)
        ));
    }
    if drain::state_present(p) && (sig.is_some() || rc != 0) {
        if sig.is_none() {
            ui.both("");
            ui.both(&format!(
                "the {what} did not finish; bringing the runners back:"
            ));
        } else {
            ui.both("bringing the runners back:");
        }
        let mut lines = crate::host::Lines::default();
        let _ = drain::restore(p, &mut lines);
        for l in lines.0 {
            ui.both(&format!("  {l}"));
        }
    }
    if let Some(r) = result {
        let _ = fs::write(
            r,
            format!("{rc} {}\n", crate::host::now_utc("%Y-%m-%dT%H:%M:%SZ")),
        );
    }
    rc
}

fn os_release() -> sys::Conf {
    sys::Conf::parse(&fs::read_to_string("/etc/os-release").unwrap_or_default())
}

type StepFn = fn(&mut Step) -> Result<(), String>;

pub fn main(o: Opts) -> i32 {
    crate::host::guard_signals();
    let p = Paths::get();
    let testing = crate::host::testing();
    if !testing && !sys::is_root() {
        crate::out::error("runyard: host bootstrap must run as root (sudo)");
        return 1;
    }
    let osr = os_release();
    let pretty = osr.values.get("PRETTY_NAME").cloned().unwrap_or_default();
    if !testing {
        let expected = std::env::var("RUNYARD_EXPECTED_OS").unwrap_or_else(|_| "26.04".into());
        let ok = osr.values.get("ID").map(String::as_str) == Some("ubuntu")
            && osr.values.get("VERSION_ID") == Some(&expected);
        if !ok && std::env::var("RUNYARD_FORCE_OS").as_deref() != Ok("1") {
            crate::out::error(&format!(
                "runyard: expected Ubuntu {expected} (same as ubuntu-latest), found {pretty}; set RUNYARD_FORCE_OS=1 to continue anyway"
            ));
            return 1;
        }
    }
    let log = p.log_dir.join(format!(
        "bootstrap-{}.log",
        crate::host::now_utc("%Y%m%dT%H%M%SZ")
    ));
    let mut ui = Ui::new(&log, o.verbose);
    ui.header(&format!("bootstrap {}: {pretty}", crate::host::hostname()));
    let _ = crate::host::mkdir_mode(&p.var_lib, 0o755);
    // One bootstrap or OS maintenance at a time (two could interleave their steps).
    let lock = match timers::take_lock(&p) {
        Ok(l) => l,
        Err(pid) => {
            say(&format!(
                "runyard: another update or OS maintenance is running (PID {pid}); watch it with: runyard sync --host {} --watch",
                crate::host::hostname()
            ));
            return 1;
        }
    };
    let rc = run_steps(&p, &mut ui, &o).err().unwrap_or(0);
    let rc = finish(&p, &mut ui, rc, Some(&p.update_result), "update");
    drop(lock);
    if rc == 0 {
        say("");
        say(&format!("{} log: {}", ui.c("32", "done."), log.display()));
        let has_runners = fs::read_dir(&p.records)
            .map(|d| {
                d.flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "json"))
            })
            .unwrap_or(false);
        if !has_runners {
            say("next: declare this host and its repositories in runyard.toml, then runyard sync");
        }
    }
    rc
}

fn run_steps(p: &Paths, ui: &mut Ui, o: &Opts) -> Result<(), i32> {
    let only = crate::host::test_env("RUNYARD_TEST_ONLY_STEPS");
    let want = |k: &str| only.as_ref().is_none_or(|o| o.split(',').any(|x| x == k));
    let mut adopted = crate::host::Lines::default();
    drain::adopt_leftover(p, &mut adopted);
    for l in adopted.0 {
        let m = ui.c("33", "!");
        say(&format!("  {m} {l}"));
        ui.log(&l);
    }
    let commit = env!("RUNYARD_COMMIT");
    let mut st = State {
        staged: None,
        switched: false,
    };
    // These steps add packages and downloads but replace nothing a running job uses, so the
    // runners keep working meanwhile.
    let early: [(&str, &str, StepFn); 9] = [
        ("preflight", "pre-flight checks", step_preflight),
        ("upgrade", "what this version changes", step_upgrade),
        ("packages", "apt packages", step_packages),
        ("gh", "GitHub CLI", step_gh),
        ("clock", "clock", step_clock),
        ("disk", "disk", step_disk),
        ("bell", "console bell off", step_bell),
        ("runner", "actions/runner and its libraries", step_runner),
        ("upgrades", "unattended security upgrades", step_upgrades),
    ];
    for (key, label, f) in early {
        if want(key) {
            ui.step(label, false, f)?;
        }
    }
    if want("stage") {
        ui.step("stage the new release", false, |s| {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let id = release::stage(p, &exe, commit)?;
            s.note(&format!("release {id} staged and checked"));
            st.staged = Some(id);
            Ok(())
        })?;
    }
    // The release is switched only while no job runs. This is the only time the runners are
    // down, and it takes seconds.
    if want("drain") && (!drain::units_active().is_empty() || p.drain_dir.join("drained").exists())
    {
        ui.step(
            "drain runners (wait for running jobs, then stop)",
            true,
            |s| {
                let host = crate::host::hostname();
                drain::drain_all(
                    p,
                    o.drain_timeout,
                    o.force,
                    &format!(
                        "closing this view (Ctrl-C) leaves the update running; to stop it and start the runners again: runyard sync --host {host} --cancel"
                    ),
                    s,
                )
            },
        )?;
    }
    if want("files") {
        ui.step("switch to the new release", false, |s| {
            step_files(p, &mut st, s)
        })?;
    }
    // Every enabled runner, also ones that were not running before.
    ui.step("start runners again", true, |s| step_restore(p, &mut st, s))?;
    // Read by `runyard update`: when the checkout is still at this commit, nothing to apply.
    if !commit.is_empty() && !crate::host::testing() {
        let _ = crate::host::write_atomic(
            &p.opt.join("bootstrapped-commit"),
            format!("{commit}\n").as_bytes(),
            0o644,
        );
    }
    Ok(())
}

/// `runyard host rollback`: back to the release before the current one, the safe way: drain
/// (nothing forced), switch back, turn off services whose entry point that release lacks, and
/// start the runners. Runners are started again however it ends.
pub fn rollback(drain_timeout: u64) -> i32 {
    crate::host::guard_signals();
    let p = Paths::get();
    if !crate::host::testing() && !sys::is_root() {
        crate::out::error("runyard: host rollback must run as root (sudo)");
        return 1;
    }
    let log = p.log_dir.join(format!(
        "rollback-{}.log",
        crate::host::now_utc("%Y%m%dT%H%M%SZ")
    ));
    let mut ui = Ui::new(&log, false);
    ui.header(&format!("rollback {}", crate::host::hostname()));
    let lock = match timers::take_lock(&p) {
        Ok(l) => l,
        Err(pid) => {
            say(&format!(
                "runyard: an update or OS maintenance is running (PID {pid}); try again when it has ended"
            ));
            return 1;
        }
    };
    let rc = (|| -> Result<(), i32> {
        ui.step(
            "drain runners (wait for running jobs, then stop)",
            true,
            |s| drain::drain_all(&p, drain_timeout, false, "", s),
        )?;
        ui.step("switch back to the previous release", false, |s| {
            let left = release::current(&p);
            let (id, said) = release::rollback(&p)?;
            for l in said {
                s.line(&l);
            }
            s.note(&format!("release {id} in use"));
            units_match_release(&p, left.as_deref(), s);
            let _ = sys::capture("systemctl", &["daemon-reload"]);
            // the running runyard-master is the program of the release left: start the one of
            // the release in use (a release before 0.19 has none; units_match_release put back
            // what it has)
            if p.opt
                .join("maintenance")
                .join("runyard-master.sh")
                .is_file()
                && !sys::capture("systemctl", &["restart", "runyard-master.service"]).ok
            {
                s.line("could not restart runyard-master.service");
            }
            for role in ["runyard-scout", "runyard-observe"] {
                if p.opt
                    .join("maintenance")
                    .join(format!("{role}.sh"))
                    .is_file()
                    && !sys::capture("systemctl", &["restart", &format!("{role}.service")]).ok
                {
                    s.line(&format!("could not restart {role}.service"));
                }
            }
            Ok(())
        })?;
        ui.step("start runners again", true, |s| {
            drain::restore(&p, s).map_err(|bad| format!("not running: {}", bad.join(" ")))
        })
    })()
    .err()
    .unwrap_or(0);
    let rc = finish(&p, &mut ui, rc, None, "rollback");
    drop(lock);
    rc
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Said(Vec<String>);
    impl Out for Said {
        fn line(&mut self, s: &str) {
            self.0.push(s.to_string());
        }
    }

    #[test]
    fn a_renamed_setting_keeps_its_value_under_the_new_name() {
        let mut said = Said(vec![]);
        let t =
            "# c\nRUNYARD_MAX_CONCURRENT_JOBS=4\nRUNYARD_FOLLOW=dev\nRUNYARD_PAUSE_WHEN_FULL=on\n";
        assert_eq!(
            migrated(t, &mut said),
            "# c\nRUNYARD_MAX_CONCURRENT_JOBS=4\nRUNYARD_CHANNEL=dev\n"
        );
        assert!(
            said.0
                .iter()
                .any(|l| l.contains("renamed the setting follow to channel (dev)"))
        );
        // the new name already set wins; the old line goes
        let t = "RUNYARD_CHANNEL=release\nRUNYARD_FOLLOW=dev\n";
        assert_eq!(migrated(t, &mut said), "RUNYARD_CHANNEL=release\n");
        // nothing to do: the text is kept as it is
        let t = "RUNYARD_CHANNEL=dev";
        assert_eq!(migrated(t, &mut said), t);
    }

    #[test]
    fn the_maintenance_window_keeps_what_was_set_as_os_update() {
        let mut said = Said(vec![]);
        let t = "RUNYARD_OS_UPDATE=on\nRUNYARD_OS_UPDATE_WINDOW=15:00-17:00\nRUNYARD_OS_UPDATE_DAYS=sat,sun\nRUNYARD_OS_UPDATE_OFFSET=40\n";
        let new = migrated(t, &mut said);
        assert_eq!(
            new,
            "RUNYARD_OS_UPDATE=on\nRUNYARD_MAINTENANCE_WINDOW=15:00-17:00\nRUNYARD_MAINTENANCE_DAYS=sat,sun\nRUNYARD_MAINTENANCE_OFFSET=40\n"
        );
        assert!(said.0.iter().any(|l| {
            l.contains("renamed the setting os-update-window to maintenance-window (15:00-17:00)")
        }));
        // and the plan reads the same from the file before and after
        let (a, b) = (sys::Conf::parse(t), sys::Conf::parse(&new));
        let plan = |c: &sys::Conf| {
            let p = super::super::osupdate::plan(c, "node-beta").unwrap();
            (p.window, p.days, p.offset_min)
        };
        assert_eq!(plan(&a), plan(&b));
        assert_eq!(plan(&b), ("15:00-17:00".into(), "sat,sun".into(), 40));
    }
}
