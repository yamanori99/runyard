//! `runyard host unit of|install|uninstall`: root takes a runner's unit name only from its own
//! record or from a unit file systemd already has for that instance's user, never from what a job
//! can write into the runner directory, and writes the unit from its own template. With root,
//! useradd and runuser: the runner user's own `host prepare-runner` and `host forget-service`.
//! (The name rules themselves are unit tests of the binary: instance::tests.)

use std::process::Command;
use testkit::Sandbox;

const BIN: &str = env!("CARGO_BIN_EXE_runyard");

fn sandbox(name: &str) -> Sandbox {
    let mut s = Sandbox::new(&format!("unit-{name}"), &["systemctl"]);
    s.mkdir("systemd");
    s.mkdir("records");
    s.mkdir("srv/paper/actions-runner");
    s.set("conf", &format!("LAB_RUNNER_ROOT={}\n", s.s("srv")));
    for (k, v) in [
        ("LAB_RUNNER_CONF", "conf"),
        ("LAB_RUNNER_OPT", "opt"),
        ("LAB_RUNNER_SYSTEMD_DIR", "systemd"),
        ("LAB_RUNNER_RECORDS", "records"),
    ] {
        let p = s.s(v);
        s.setenv(k, &p);
    }
    s
}

fn unit_of(s: &Sandbox, inst: &str) -> Option<String> {
    let r = s.run(BIN, &["host", "unit", "of", inst], &[]);
    r.ok().then(|| r.out.trim().to_string())
}

#[test]
fn a_name_planted_in_the_runner_directory_is_not_used() {
    let s = sandbox("planted");
    let svc = "srv/paper/actions-runner/.service";
    s.set(svc, "actions.runner.x/../../evil.service\n");
    assert_eq!(unit_of(&s, "paper"), None, "a path with ..");
    s.set(svc, "/srv/lab-runner/paper/evil.service\n");
    assert_eq!(unit_of(&s, "paper"), None, "an absolute path");
    s.set(svc, "actions.runner.other.service\n");
    s.set(
        "systemd/actions.runner.other.service",
        "[Service]\nUser=root\n",
    );
    assert_eq!(
        unit_of(&s, "paper"),
        None,
        "a unit file that does not run as gha-paper"
    );
    let svc_sh = "actions.runner.o-r.host-a-paper.service";
    s.set(svc, &format!("{svc_sh}\n"));
    s.set(&format!("systemd/{svc_sh}"), "[Service]\nUser=gha-paper\n");
    assert_eq!(
        unit_of(&s, "paper").as_deref(),
        Some(svc_sh),
        "an svc.sh install of this instance is recognised"
    );
    // as add records it: the root record wins over a changed .service
    s.set("records/paper.unit", &format!("{svc_sh}\n"));
    s.set(svc, "actions.runner.other.service\n");
    assert_eq!(unit_of(&s, "paper").as_deref(), Some(svc_sh));
}

#[test]
fn install_writes_the_unit_from_the_template_and_uninstall_removes_it() {
    let s = sandbox("install");
    s.mkdir("srv/new/actions-runner");
    // what a job could leave for svc.sh to use as root
    s.set(
        "srv/new/actions-runner/actions.runner.service.template",
        "[Service]\nUser=root\nExecStart=/tmp/evil\n",
    );
    let r = s.run(BIN, &["host", "unit", "install", "new"], &[]);
    assert!(r.ok(), "{}", r.out);
    let u = r.out.trim().to_string();
    assert_eq!(u, "actions.runner.lab-new.service", "a fixed name");
    let unit = s.get(&format!("systemd/{u}"));
    assert!(unit.lines().any(|l| l == "User=gha-new"), "{unit}");
    let exec = format!("ExecStart={}/actions-runner/runsvc.sh", s.s("srv/new"));
    assert!(unit.lines().any(|l| l == exec), "{unit}");
    assert!(!unit.contains("evil"), "nothing from the runner directory");
    assert_eq!(s.get("records/new.unit").trim(), u, "the name is recorded");
    s.mkdir(&format!("systemd/{u}.d"));
    let r = s.run(BIN, &["host", "unit", "uninstall", "new"], &[]);
    assert!(r.ok(), "{}", r.out);
    for gone in [
        format!("systemd/{u}"),
        format!("systemd/{u}.d"),
        "records/new.unit".into(),
    ] {
        assert!(!s.exists(&gone), "{gone} is left");
    }
    assert!(
        s.get("calls")
            .lines()
            .any(|l| l == format!("systemctl disable --now {u}")),
        "disabled and stopped by name: {}",
        s.get("calls")
    );
}

fn have(p: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {p}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn sh(cmd: &str) -> (bool, String) {
    let o = Command::new("sh").args(["-c", cmd]).output();
    match o {
        Ok(o) => (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        ),
        Err(e) => (false, e.to_string()),
    }
}

/// The service script the unit runs (missing on runners registered by 0.7.0: status 203/EXEC),
/// and svc.sh's marker. Needs root, useradd and runuser; skipped (and says so) otherwise.
#[test]
fn the_runner_user_prepares_its_service_script_and_forgets_svc_sh() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 || !have("useradd") || !have("runuser") {
        eprintln!("skip - needs root, useradd and runuser");
        return;
    }
    let (ok, d) =
        sh("d=$(mktemp -d /var/tmp/runyard-unit-test.XXXXXX) && chmod 0755 $d && echo $d");
    assert!(ok, "{d}");
    let d = d.trim().to_string();
    let u = format!("gha-ut{}", std::process::id());
    let home = format!("{d}/home");
    let prog = format!("{d}/runyard");
    let as_user = |args: &str| {
        sh(&format!(
            "runuser -u {u} -- env -i PATH=/usr/bin:/bin {prog} {args} 2>&1"
        ))
    };
    let setup = sh(&format!(
        "cp {BIN} {prog} && chmod 0755 {prog} && useradd --system --home-dir {home} --create-home --shell /usr/sbin/nologin {u} && runuser -u {u} -- mkdir -p {home}/actions-runner/bin && printf '#!/bin/bash\\necho service\\n' | runuser -u {u} -- tee {home}/actions-runner/bin/runsvc.sh >/dev/null"
    ));
    assert!(setup.0, "{}", setup.1);
    let script = format!("{home}/actions-runner/runsvc.sh");
    let (ok, out) = as_user("host prepare-runner");
    let owner = sh(&format!("stat -c %U {script}")).1;
    let r1 = ok && sh(&format!("test -x {script}")).0 && owner.trim() == u;
    let (ok2, out2) = as_user("host prepare-runner");
    let (ok3, out3) = sh(&format!("{prog} host prepare-runner 2>&1"));
    sh(&format!(
        "echo actions.runner.x.service | runuser -u {u} -- tee {home}/actions-runner/.service >/dev/null"
    ));
    let (ok4, out4) = as_user("host forget-service");
    let marker_gone = !std::path::Path::new(&format!("{home}/actions-runner/.service")).exists();
    let (ok5, out5) = as_user("host forget-service");
    sh(&format!("userdel {u}; rm -rf -- {d}"));
    assert!(
        r1,
        "the runner user copies bin/runsvc.sh where ExecStart points: {out}"
    );
    assert!(
        ok2 && out2.trim().is_empty(),
        "running it again changes nothing: {out2}"
    );
    assert!(
        !ok3 && out3.contains("must run as a runner user of runyard"),
        "it refuses anyone but a runner user: {out3}"
    );
    assert!(
        ok4 && marker_gone && out4.contains("left by svc.sh"),
        "the marker svc.sh left is deleted: {out4}"
    );
    assert!(
        ok5 && out5.trim().is_empty(),
        "without the marker nothing: {out5}"
    );
}
