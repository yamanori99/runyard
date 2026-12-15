//! `runyard host unit of|install|uninstall`: root takes a runner's unit name only from its own
//! record, never from what a job can write into the runner directory, and writes the unit's
//! drop-in from its own template. (The name rules themselves are unit tests of the binary:
//! instance::tests.)

use testkit::Sandbox;

const BIN: &str = env!("CARGO_BIN_EXE_runyard");
const KEY: &str = "o.paper.1";
const UNIT: &str = "runyard-runner@o.paper.1.service";

fn sandbox(name: &str) -> Sandbox {
    let mut s = Sandbox::new(&format!("unit-{name}"), &["systemctl"]);
    s.mkdir("systemd");
    s.mkdir("records");
    s.mkdir(&format!("srv/{KEY}/actions-runner"));
    s.set("conf", &format!("RUNYARD_ROOT={}\n", s.s("srv")));
    for (k, v) in [
        ("RUNYARD_CONF", "conf"),
        ("RUNYARD_OPT", "opt"),
        ("RUNYARD_SYSTEMD_DIR", "systemd"),
        ("RUNYARD_RECORDS", "records"),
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
    // what svc.sh of actions/runner leaves, or a job could write
    s.set(
        &format!("srv/{KEY}/actions-runner/.service"),
        "runyard-runner@o.other.1.service\n",
    );
    assert_eq!(unit_of(&s, KEY), None, "nothing from the runner directory");
    s.set(&format!("records/{KEY}.unit"), "../../evil.service\n");
    assert_eq!(unit_of(&s, KEY), None, "a record that names no runner unit");
    s.set(&format!("records/{KEY}.unit"), &format!("{UNIT}\n"));
    assert_eq!(unit_of(&s, KEY).as_deref(), Some(UNIT), "the root record");
}

#[test]
fn install_writes_the_unit_from_the_template_and_uninstall_removes_it() {
    let s = sandbox("install");
    // the release in use, as an installed host has it
    s.set(
        "opt/current/systemd/runyard-runner@.service",
        include_str!("../host/systemd/runyard-runner@.service"),
    );
    // what a job could leave for svc.sh to use as root
    s.set(
        &format!("srv/{KEY}/actions-runner/actions.runner.service.template"),
        "[Service]\nUser=root\nExecStart=/tmp/evil\n",
    );
    let r = s.run(BIN, &["host", "unit", "install", KEY], &[]);
    assert!(r.ok(), "{}", r.out);
    let u = r.out.trim().to_string();
    assert_eq!(u, UNIT, "a fixed name");
    assert!(s.exists("systemd/runyard-runner@.service"), "the template");
    let dropin = s.get(&format!("systemd/{u}.d/instance.conf"));
    assert!(
        dropin
            .lines()
            .any(|l| l.starts_with("User=ry-paper-") && l.ends_with("-1")),
        "{dropin}"
    );
    let exec = format!(
        "ExecStart={}/actions-runner/bin/Runner.Listener run",
        s.s(&format!("srv/{KEY}"))
    );
    assert!(dropin.lines().any(|l| l.starts_with(&exec)), "{dropin}");
    assert!(
        !dropin.contains("evil"),
        "nothing from the runner directory"
    );
    assert_eq!(
        s.get(&format!("records/{KEY}.unit")).trim(),
        u,
        "the name is recorded"
    );
    let r = s.run(BIN, &["host", "unit", "uninstall", KEY], &[]);
    assert!(r.ok(), "{}", r.out);
    for gone in [format!("systemd/{u}.d"), format!("records/{KEY}.unit")] {
        assert!(!s.exists(&gone), "{gone} is left");
    }
    assert!(
        s.exists("systemd/runyard-runner@.service"),
        "the template stays for the other runners"
    );
    assert!(
        s.get("calls")
            .lines()
            .any(|l| l == format!("systemctl disable --now {u}")),
        "disabled and stopped by name: {}",
        s.get("calls")
    );
}
