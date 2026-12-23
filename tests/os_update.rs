//! `runyard host os-update` with stand-in apt-get, dpkg, systemctl, journalctl and pgrep
//! (testkit) and a fixed clock: it runs only in this host's part of the quiet window and once per
//! window, upgrades with the runners drained, reboots only when a package asks for it (the runners
//! stay stopped until the recover check after the boot has seen them come back), and skips the
//! cycle instead of cutting a job off.

use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;
use testkit::{Run, Sandbox};

const BIN: &str = env!("CARGO_BIN_EXE_runyard");
/// 2026-12-11 18:30 UTC, inside the default window 18:00-21:00 UTC (03:00-06:00 JST).
const T0: i64 = 1797013800;
const LIBFOO: &str = "Inst libfoo [1] (2 Ubuntu:26.04/noble-updates [amd64])\n";
const KERNEL: &str = "Inst linux-image [1] (2 Ubuntu:26.04/noble-updates [amd64])\n";

fn host(name: &str) -> Sandbox {
    let mut s = Sandbox::new(
        &format!("os-{name}"),
        &["systemctl", "journalctl", "pgrep", "apt-get", "dpkg"],
    );
    for (k, v) in [
        ("RUNYARD_CONF", "conf"),
        ("RUNYARD_VAR", "var"),
        ("RUNYARD_DRAIN_DIR", "var/maintenance"),
        ("RUNYARD_DRAIN_LEGACY_DIR", "legacy"),
        ("RUNYARD_LOCK", "bootstrap.pid"),
        ("RUNYARD_MASTER_LOCK", "balance.lock"),
        ("RUNYARD_OS_DIR", "var/os-update"),
        ("RUNYARD_LOG_DIR", "logs"),
        ("RUNYARD_REBOOT_REQUIRED", "reboot-required"),
        ("RUNYARD_RECORDS", "records"),
        ("RUNYARD_SEAT_DIR", "seats"),
    ] {
        let p = s.s(v);
        s.setenv(k, &p);
    }
    for (k, v) in [
        ("RUNYARD_TEST_HOSTNAME", "node-alpha"),
        ("RUNYARD_TEST_BOOT_ID", "boot-1"),
        ("RUNYARD_DRAIN_POLL", "0.2"),
        ("RUNYARD_RESTORE_WAIT", "0"),
        ("RUNYARD_RETRY_DELAY", "0"),
    ] {
        s.setenv(k, v);
    }
    s.set("conf", "RUNYARD_MAX_CONCURRENT_JOBS=2\n");
    s.set(
        "active",
        "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\n",
    );
    s.set(
        "enabled",
        "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\n",
    );
    // the root-owned records name the runner units (a template's instances are not unit files)
    for k in ["o.r.1", "o.r.2"] {
        s.set(
            &format!("records/{k}.unit"),
            &format!("runyard-runner@{k}.service\n"),
        );
    }
    for f in ["busy", "log", "apt", "frozen-units"] {
        s.set(f, "");
    }
    s
}

fn os(s: &Sandbox, now: i64, args: &[&str], extra: &[(&str, &str)]) -> Run {
    let n = now.to_string();
    let mut a = vec!["host", "os-update"];
    a.extend_from_slice(args);
    let mut e = vec![("RUNYARD_TEST_NOW", n.as_str())];
    e.extend_from_slice(extra);
    s.run(BIN, &a, &e)
}

fn recover(s: &Sandbox, now: i64, extra: &[(&str, &str)]) -> Run {
    let n = now.to_string();
    let mut e = vec![("RUNYARD_TEST_NOW", n.as_str())];
    e.extend_from_slice(extra);
    s.run(BIN, &["host", "wreck"], &e)
}

fn all_running(s: &Sandbox) -> bool {
    let mut v: Vec<String> = s.get("active").lines().map(String::from).collect();
    v.sort();
    v == [
        "runyard-runner@o.r.1.service",
        "runyard-runner@o.r.2.service",
    ]
}

fn last(s: &Sandbox) -> String {
    s.get("var/os-update/last")
}

fn stops(s: &Sandbox) -> usize {
    s.get("log")
        .lines()
        .filter(|l| l.starts_with("stop"))
        .count()
}

#[test]
fn it_runs_only_in_its_part_of_the_window() {
    let s = host("window");
    s.set("upgradable", LIBFOO);
    let r = os(&s, T0 - 7200, &["--scheduled"], &[]);
    assert!(
        r.ok() && s.get("apt").is_empty() && last(&s).is_empty(),
        "outside the window: {}",
        r.out
    );
    os(
        &s,
        T0 - 1500,
        &["--scheduled"],
        &[("RUNYARD_TEST_HOSTNAME", "node-beta")],
    );
    assert!(
        s.get("apt").is_empty(),
        "node-beta starts 20 minutes into the window"
    );
    s.set(
        "conf",
        "RUNYARD_MAX_CONCURRENT_JOBS=2\nRUNYARD_OS_UPDATE=off\n",
    );
    os(&s, T0, &["--scheduled"], &[]);
    assert!(s.get("apt").is_empty(), "os-update off");
}

#[test]
fn nothing_to_upgrade_stops_nothing() {
    let s = host("uptodate");
    let r = os(&s, T0, &["--scheduled"], &[]);
    assert!(r.ok() && last(&s).contains(" ok up to date"), "{}", r.out);
    assert!(all_running(&s) && stops(&s) == 0);
}

#[test]
fn upgrades_with_the_runners_drained_and_once_per_window() {
    let s = host("upgrade");
    s.set("upgradable", LIBFOO);
    s.set("busy", "user-o.r.1\n");
    let busy = s.p("busy");
    let t = std::thread::spawn(move || {
        sleep(Duration::from_secs(1));
        let _ = std::fs::write(busy, "");
    });
    let r = os(&s, T0, &["--scheduled"], &[]);
    let _ = t.join();
    assert!(r.ok() && r.out.contains("waiting for o/r #1"), "{}", r.out);
    assert!(
        s.get("apt").contains("--force-confold full-upgrade"),
        "non-interactive, keeping changed config files"
    );
    assert_eq!(
        stops(&s),
        2,
        "upgraded only after both runners were stopped"
    );
    assert!(all_running(&s) && !s.get("log").contains("reboot"));
    assert!(
        last(&s).contains(" ok 1 package(s) upgraded; no reboot needed"),
        "{}",
        last(&s)
    );
    s.set("apt", "");
    os(&s, T0 + 900, &["--scheduled"], &[]);
    assert!(
        s.get("apt").is_empty(),
        "the next check in the same window does nothing"
    );
}

#[test]
fn a_reboot_keeps_the_runners_stopped_until_they_come_back() {
    let s = host("reboot");
    s.set("upgradable", KERNEL);
    let r = os(&s, T0, &["--scheduled"], &[("FAKE_NEEDS_REBOOT", "1")]);
    assert!(
        r.ok()
            && s.get("log").lines().any(|l| l == "reboot")
            && s.get("active").trim().is_empty()
            && last(&s).contains(" rebooting ")
            && last(&s).contains("linux-image"),
        "{}\n{}",
        r.out,
        last(&s)
    );
    recover(&s, T0 + 60, &[]);
    assert!(
        s.get("active").trim().is_empty(),
        "before the reboot the recover check starts nothing"
    );
    // the boot starts the enabled runners
    s.set(
        "active",
        "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\n",
    );
    let _ = std::fs::remove_file(s.p("reboot-required"));
    recover(&s, T0 + 300, &[("RUNYARD_TEST_BOOT_ID", "boot-2")]);
    assert!(
        all_running(&s) && last(&s).contains(" ok rebooted for updates; all 2 runner(s) came back"),
        "{}",
        last(&s)
    );
    assert!(!s.exists("var/maintenance/state") && !s.exists("var/os-update/pending-reboot"));
}

#[test]
fn runners_on_standby_after_the_reboot_came_back() {
    // Right after a boot no runner is online until the job network has been checked: each one is
    // on standby (offline on purpose, waiting for a seat). That is not a failure.
    let s = host("standby");
    s.set("upgradable", KERNEL);
    os(&s, T0, &["--scheduled"], &[("FAKE_NEEDS_REBOOT", "1")]);
    // the starts after the boot are skipped: the job network has not been checked yet
    s.set(
        "start-skips",
        "runyard-runner@o.r.1.service\nrunyard-runner@o.r.2.service\n",
    );
    let _ = std::fs::remove_file(s.p("reboot-required"));
    for k in ["o.r.1", "o.r.2"] {
        s.set(&format!("seats/wait.runyard-runner@{k}.service"), "1.0\n");
    }
    recover(&s, T0 + 300, &[("RUNYARD_TEST_BOOT_ID", "boot-2")]);
    assert!(
        last(&s).contains(" ok rebooted for updates; all 2 runner(s) came back (0 online, 0 starting, 2 on standby)"),
        "{}",
        last(&s)
    );
}

#[test]
fn a_runner_neither_online_nor_on_standby_after_the_reboot_is_a_failure() {
    let s = host("down");
    s.set("upgradable", KERNEL);
    os(&s, T0, &["--scheduled"], &[("FAKE_NEEDS_REBOOT", "1")]);
    // o.r.2 does not start, and it is not on standby either
    s.set("start-skips", "runyard-runner@o.r.2.service\n");
    let _ = std::fs::remove_file(s.p("reboot-required"));
    recover(&s, T0 + 300, &[("RUNYARD_TEST_BOOT_ID", "boot-2")]);
    assert!(
        last(&s)
            .contains(" failed rebooted for updates; NOT running: runyard-runner@o.r.2.service")
            && !last(&s).contains("o.r.1"),
        "{}",
        last(&s)
    );
}

#[test]
fn a_reboot_that_does_not_happen_is_recorded_and_the_runners_restarted() {
    let s = host("noreboot");
    s.set("upgradable", KERNEL);
    os(&s, T0, &["--scheduled"], &[("FAKE_NEEDS_REBOOT", "1")]);
    recover(&s, T0 + 700, &[]);
    assert!(
        all_running(&s) && last(&s).contains(" failed the reboot asked for did not happen"),
        "{}",
        last(&s)
    );
}

#[test]
fn a_job_past_the_window_skips_the_cycle() {
    let s = host("late");
    s.set("upgradable", LIBFOO);
    os(&s, T0 + 9000 - 60, &["--scheduled"], &[]);
    assert!(
        last(&s).contains(" skipped too little of the window left") && stops(&s) == 0,
        "{}",
        last(&s)
    );
    let s = host("busy");
    s.set("upgradable", LIBFOO);
    s.set("busy", "user-o.r.1\n");
    // the old name of --job-wait still works
    os(&s, T0, &["--drain-timeout", "1"], &[]);
    assert!(!s.get("apt").contains("--force-confold") && all_running(&s));
    assert!(
        last(&s).contains(" skipped a job did not finish within --job-wait"),
        "{}",
        last(&s)
    );
    assert!(!s.exists("var/maintenance/state"));
    let s = host("busy-new");
    s.set("upgradable", LIBFOO);
    s.set("busy", "user-o.r.1\n");
    os(&s, T0, &["--job-wait", "1s"], &[]);
    assert!(
        last(&s).contains(" skipped a job did not finish within --job-wait") && all_running(&s)
    );
}

#[test]
fn sigterm_while_draining_upgrades_nothing() {
    let s = host("term");
    s.set("upgradable", LIBFOO);
    s.set("busy", "user-o.r.1\n");
    let mut c = Command::new(BIN);
    c.args(["host", "os-update", "--scheduled"])
        .env("FAKE", s.t.path())
        .env("PATH", &s.path)
        .env("RUNYARD_TEST_NOW", T0.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in &s.env {
        c.env(k, v);
    }
    let mut child = c.spawn().unwrap_or_else(|e| panic!("{e}"));
    sleep(Duration::from_millis(1500));
    // SAFETY: a signal to our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let st = child.wait().unwrap_or_else(|e| panic!("{e}"));
    assert!(!st.success(), "exits non-zero");
    assert!(!s.get("apt").contains("--force-confold") && all_running(&s));
    assert!(!s.exists("var/maintenance/state"));
}

/// unattended-upgrades keeps a helper running all the time (`unattended-upgrade-shutdown
/// --wait-for-signal`, process name `unattended-upgr`, as of a run). Only a run holds OS
/// maintenance back, not the helper: before 0.19.1 the helper alone made every cycle wait.
#[test]
fn the_resident_unattended_upgrades_helper_does_not_hold_maintenance_back() {
    let s = host("uu-helper");
    s.set("upgradable", LIBFOO);
    let helper = s.p("unattended-upgrade-shutdown");
    std::os::unix::fs::symlink("/bin/sleep", &helper).unwrap_or_else(|e| panic!("{e}"));
    let mut h = std::process::Command::new(&helper)
        .arg("60")
        .spawn()
        .unwrap_or_else(|e| panic!("{e}"));
    let r = os(&s, T0, &["--scheduled"], &[]);
    let _ = h.kill();
    let _ = h.wait();
    assert!(!r.out.contains("unattended-upgrades"), "{}", r.out);
    assert!(
        last(&s).contains(" ok 1 package(s) upgraded"),
        "{}\n{}",
        r.out,
        last(&s)
    );
}

/// Setting follow: runyard's own new build is looked for first in the window (host/follow.rs).
/// Here only what is published is laid out (RUNYARD_DOWNLOAD_BASE): a build that cannot be
/// checked is not installed, and the OS updates go on.
fn published(s: &Sandbox, latest: &str) -> String {
    let d = s.p("rel");
    let _ = std::fs::create_dir_all(&d);
    let _ = std::fs::write(d.join("latest"), format!("{latest}\n"));
    format!("file://{}", d.display())
}

fn follow_last(s: &Sandbox) -> String {
    s.get("var/follow/last")
}

#[test]
fn follow_off_looks_for_nothing() {
    let s = host("follow-off");
    s.set(
        "conf",
        "RUNYARD_MAX_CONCURRENT_JOBS=2\nRUNYARD_CHANNEL=off\n",
    );
    let base = published(&s, "v99.0.0");
    let r = os(
        &s,
        T0,
        &["--scheduled"],
        &[("RUNYARD_DOWNLOAD_BASE", base.as_str())],
    );
    assert!(r.ok() && follow_last(&s).is_empty(), "{}", r.out);
    assert!(last(&s).contains(" ok up to date"), "{}", last(&s));
}

#[test]
fn follow_never_goes_back_to_an_older_release() {
    let s = host("follow-older");
    let base = published(&s, "v0.0.1");
    let r = os(
        &s,
        T0,
        &["--scheduled"],
        &[("RUNYARD_DOWNLOAD_BASE", base.as_str())],
    );
    assert!(
        r.ok()
            && follow_last(&s).contains(" ok this host runs ")
            && follow_last(&s).contains("newer than the latest release v0.0.1"),
        "{}\n{}",
        r.out,
        follow_last(&s)
    );
    assert!(
        last(&s).contains(" ok up to date"),
        "the OS part ran: {}",
        last(&s)
    );
}

#[test]
fn follow_installs_nothing_it_cannot_check_and_the_os_updates_go_on() {
    let s = host("follow-unchecked");
    let base = published(&s, "v99.0.0");
    let tokens = s.p("tokens");
    let _ = std::fs::create_dir_all(&tokens);
    let tokens = tokens.display().to_string();
    let env = [
        ("RUNYARD_DOWNLOAD_BASE", base.as_str()),
        ("RUNYARD_TOKENS", tokens.as_str()),
    ];
    s.set("upgradable", LIBFOO);
    let r = os(&s, T0, &["--scheduled"], &env);
    let f = follow_last(&s);
    assert!(
        r.ok()
            && f.contains(" failed v99.0.0: no read token in ")
            && f.contains("nothing was changed"),
        "{}\n{f}",
        r.out
    );
    assert!(
        last(&s).contains(" ok 1 package(s) upgraded"),
        "the OS updates ran in the same check: {}",
        last(&s)
    );
    // once per window: the next check does not try again
    let r = os(&s, T0 + 900, &["--scheduled"], &env);
    assert!(r.ok() && follow_last(&s) == f, "{}", r.out);
    // with a token, an archive that is not there is refused the same way
    let _ = std::fs::write(
        s.p("tokens/example"),
        format!("github_pat_{}\n", "A".repeat(60)),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            s.p("tokens/example"),
            std::fs::Permissions::from_mode(0o600),
        );
    }
    let r = os(&s, T0 + 86400, &["--scheduled"], &env);
    let f = follow_last(&s);
    assert!(
        r.ok() && f.contains(" failed v99.0.0: could not download ") && f.contains("SHA256SUMS"),
        "{}\n{f}",
        r.out
    );
}

/// `host install`: the one way a host installs a build (its window, `runyard sync`).
#[test]
fn install_names_what_it_refuses_and_changes_nothing() {
    let s = host("install");
    // not a build
    let r = s.run(BIN, &["host", "install", "latest"], &[]);
    assert!(
        !r.ok() && r.out.contains("'latest' names no build"),
        "{}",
        r.out
    );
    // the newest of the channel, without a read token: refused, recorded, nothing changed
    let base = published(&s, "v99.0.0");
    let tokens = s.p("tokens");
    let _ = std::fs::create_dir_all(&tokens);
    let tokens = tokens.display().to_string();
    let env = [
        ("RUNYARD_DOWNLOAD_BASE", base.as_str()),
        ("RUNYARD_TOKENS", tokens.as_str()),
    ];
    let r = s.run(BIN, &["host", "install"], &env);
    let f = follow_last(&s);
    assert!(
        !r.ok()
            && r.out.contains("installing v99.0.0 over ")
            && f.contains(" failed v99.0.0: no read token in ")
            && f.contains("nothing was changed"),
        "{}\n{f}",
        r.out
    );
    // a delivered build that is not the one named
    let inbox = s.p("incoming");
    let _ = std::fs::create_dir_all(&inbox);
    let _ = std::fs::write(inbox.join("tag"), "v98.0.0\n");
    let inbox = inbox.display().to_string();
    let r = s.run(
        BIN,
        &["host", "install", "v99.0.0", "--from", inbox.as_str()],
        &env,
    );
    assert!(
        !r.ok() && r.out.contains("holds 'v98.0.0', not v99.0.0") && all_running(&s),
        "{}",
        r.out
    );
}
