//! End-to-end tests of the binary against a fake root and fake system commands.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

/// The oldest version a sync takes over: the minor release before this one (`OLDEST_FROM`, which
/// each minor raises), so these tests follow it.
fn oldest_taken_over() -> String {
    let mut v = env!("CARGO_PKG_VERSION").split(['.', '-']);
    let major = v.next().unwrap();
    let minor: u64 = v.next().unwrap().parse().unwrap();
    format!("{major}.{}.0", minor - 1)
}

const TOKEN: &str = "AAAATESTTOKEN0123456789ZZ";

struct Fake {
    dir: PathBuf,
}

impl Fake {
    fn new(name: &str) -> Fake {
        // files as root installs them (umask 022), whatever the umask of the user running the
        // tests (Ubuntu gives users 002), since doctor checks their modes
        // SAFETY: umask has no preconditions.
        unsafe { libc::umask(0o022) };
        let dir = std::env::temp_dir().join(format!("runyard-it-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("root")).unwrap();
        Fake { dir }
    }
    fn root(&self) -> PathBuf {
        self.dir.join("root")
    }
    /// The published development build of the commit this test binary was built from (as
    /// GitHub's pre-release `dev-<commit>` lays it out), for `run_dev`: what `--host` gives a host from a
    /// development build.
    fn published_dev(&self) {
        let head = Command::new("git")
            .args(["-C", env!("CARGO_MANIFEST_DIR"), "rev-parse", "HEAD"])
            .output()
            .unwrap();
        let commit = String::from_utf8_lossy(&head.stdout).trim().to_string();
        assert_eq!(commit.len(), 40, "the tests need runyard's git checkout");
        let name = format!("runyard-dev-{commit}-x86_64-unknown-linux-musl");
        let tag = format!("dev-{}", &commit[..12]);
        let d = self.dir.join("rel/download").join(&tag);
        fs::create_dir_all(self.dir.join("rel")).unwrap();
        fs::write(self.dir.join("rel/dev-latest"), format!("{tag}\n")).unwrap();
        let stage = self.dir.join("stage").join(&name);
        fs::create_dir_all(&stage).unwrap();
        fs::create_dir_all(&d).unwrap();
        fs::write(stage.join("runyard"), "#!/bin/sh\n").unwrap();
        let ok = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "tar -C {} -czf {name}.tar.gz {name} && sha256sum {name}.tar.gz > SHA256SUMS",
                self.dir.join("stage").display()
            ))
            .current_dir(&d)
            .status()
            .unwrap();
        assert!(ok.success());
    }
    /// `run` against the releases laid out by `published_dev`.
    fn run_dev(&self, args: &[&str]) -> (i32, String, String) {
        let path = format!(
            "{}:{}",
            self.dir.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let o = Command::new(env!("CARGO_BIN_EXE_runyard"))
            .args(args)
            .env("PATH", path)
            .env("FAKE_DIR", &self.dir)
            .env("HOME", self.dir.join("home"))
            .env("RUNYARD_TESTING", "1")
            // the output's marks follow the locale: the same on every machine
            .env("LC_ALL", "C")
            .env(
                "RUNYARD_DOWNLOAD_BASE",
                format!("file://{}", self.dir.join("rel").display()),
            )
            .env_remove("RUNYARD_DIR")
            .env_remove("RUNYARD_FILE")
            .env_remove("RUNYARD_FLEET")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    }
    fn write(&self, rel: &str, text: &str) {
        let p = self.root().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    fn tool(&self, name: &str, body: &str) {
        let p = self.dir.join("bin").join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let path = format!(
            "{}:{}",
            self.dir.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let o = Command::new(env!("CARGO_BIN_EXE_runyard"))
            .args(args)
            .env("PATH", path)
            .env("FAKE_DIR", &self.dir)
            .env("HOME", self.dir.join("home"))
            .env_remove("RUNYARD_DIR")
            .env_remove("RUNYARD_FILE")
            .env_remove("RUNYARD_FLEET")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    }
    fn host(&self) {
        self.write(
            "etc/runyard/runyard.conf",
            "RUNYARD_ROOT=/srv/runyard\nRUNYARD_MIN_FREE_GIB=1\n",
        );
        self.write(
            "etc/os-release",
            "ID=ubuntu\nVERSION_ID=\"26.04\"\nPRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\n",
        );
        self.write("etc/hostname", "host-a\n");
        self.write(
            "proc/meminfo",
            "MemTotal: 20000000 kB\nMemAvailable: 15000000 kB\n",
        );
        self.write("sys/class/hwmon/hwmon2/name", "coretemp\n");
        self.write("sys/class/hwmon/hwmon2/temp1_input", "47000\n");
        self.write("sys/class/hwmon/hwmon2/temp2_input", "52000\n");
        self.write(
            "etc/apt/apt.conf.d/20auto-upgrades",
            "APT::Periodic::Unattended-Upgrade \"1\";\n",
        );
        self.write(
            "opt/runyard/dist/actions-runner-linux-x64-2.339.0.tar.gz",
            "x",
        );
        // the 0.7.0 layout: hook entry points that run the program of the release in use
        for (h, a) in [
            ("job-started.sh", "job-started"),
            ("job-completed.sh", "job-completed"),
        ] {
            self.write(
                &format!("opt/runyard/hooks/{h}"),
                &format!("#!/bin/sh\n# Installed by runyard: runs the program of the release in use.\nexec /opt/runyard/current/bin/runyard hook {a} \"$@\"\n"),
            );
        }
        self.write(
            "opt/runyard/releases/20261211T120000Z-abc1234/bin/runyard",
            "program",
        );
        self.write("usr/local/bin/runyard", "program");
        std::os::unix::fs::symlink(
            "releases/20261211T120000Z-abc1234",
            self.root().join("opt/runyard/current"),
        )
        .unwrap();
        // its channel made sure an hour ago that it runs a current runyard
        let now = std::process::Command::new("date")
            .args(["-u", "-d", "1 hour ago", "+%Y-%m-%dT%H:%M:%SZ"])
            .output()
            .unwrap();
        self.write(
            "var/lib/runyard/follow/history",
            &format!(
                "{} ok up to date (the latest release)\n",
                String::from_utf8_lossy(&now.stdout).trim()
            ),
        );
        // example.paper-2026.1: registered and running; example.draft.1: created but never
        // registered
        let rd = "srv/runyard/example.paper-2026.1/actions-runner";
        self.write(
            &format!("{rd}/.runner"),
            "\u{feff}{\"agentName\":\"host-a-1\",\"gitHubUrl\":\"https://github.com/example/paper-2026\"}",
        );
        self.write(&format!("{rd}/.credentials"), "{\"scheme\":\"OAuth\"}");
        self.write(&format!("{rd}/.credentials_rsaparams"), "{\"d\":\"x\"}");
        self.write(
            "etc/runyard/instances/example.paper-2026.1.unit",
            &format!("{PAPER_UNIT}\n"),
        );
        self.write(
            &format!("{rd}/.env"),
            "ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh\nACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh\n",
        );
        fs::create_dir_all(
            self.root()
                .join("srv/runyard/example.draft.1/actions-runner"),
        )
        .unwrap();
        self.tool(
            "systemctl",
            r#"case "$1" in
  show) printf 'ActiveState=active\nSubState=running\n' ;;
  is-active) echo active ;;
esac"#,
        );
        // a job process of the instance user runs (exit 1 would mean: none)
        self.tool("pgrep", "exit 0");
        self.tool(
            "journalctl",
            r#"cat <<'LOG'
2026-12-11 08:00:01Z: Running job: test (1)
2026-12-11 08:05:00Z: Job test (1) completed with result: Succeeded
2026-12-11 08:06:00Z: Running job: test (2)
LOG"#,
        );
        self.tool(
            "timedatectl",
            "printf 'Timezone=UTC\\nNTPSynchronized=yes\\n'",
        );
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The unit and key of the runner the fake host has.
const PAPER_UNIT: &str = "runyard-runner@example.paper-2026.1.service";
const PAPER: &str = "example.paper-2026.1";
const DRAFT: &str = "example.draft.1";

fn root_arg(f: &Fake) -> String {
    f.root().display().to_string()
}

#[test]
fn status_lists_instances_and_jobs() {
    let f = Fake::new("status");
    f.host();
    let (code, out, err) = f.run(&["--root", &root_arg(&f), "status", "--jobs", "5"]);
    // the heading: the host and its runyard (the separator follows the locale)
    let head = out.lines().next().unwrap_or_default();
    assert!(
        head.starts_with("host-a ") && head.contains(" runyard "),
        "{out}{err}"
    );
    assert!(
        out.contains("memory: 14.3 GiB available of 19.1 GiB"),
        "{out}"
    );
    assert!(out.contains("example/paper-2026"), "{out}");
    assert!(
        out.contains(" 1 busy ")
            && out.contains("example/paper-2026 #1: test (2), since 2026-12-11 08:06:00Z"),
        "the table counts the busy runner, the list under it names its job: {out}"
    );
    assert!(
        out.contains("test (1): Succeeded at 2026-12-11 08:05:00Z"),
        "{out}"
    );
    // the draft: no service and no registration, i.e. a removed instance whose files were kept;
    // it is listed apart with the command that deletes it, and does not make the host unhealthy
    assert!(out.contains("(removed)"), "{out}");
    assert!(
        out.contains("delete with: sudo runyard remove example.draft.1 --purge"),
        "{out}"
    );
    assert!(out.contains("still running"), "{out}");
    assert_eq!(code, 0, "{out}");
}

#[test]
fn status_json() {
    let f = Fake::new("json");
    f.host();
    let (code, out, _) = f.run(&["--root", &root_arg(&f), "status", "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["schema"], 1);
    let inst = v["runners"].as_array().unwrap();
    assert_eq!(inst.len(), 2);
    // removed instances come last
    assert_eq!(inst[0]["name"], PAPER);
    assert_eq!(inst[0]["url"], "https://github.com/example/paper-2026");
    assert_eq!(inst[1]["name"], DRAFT);
    assert_eq!(inst[1]["registration_error"], "not registered");
}

fn summary(f: &Fake) -> serde_json::Value {
    let (code, out, err) = f.run(&["--root", &root_arg(f), "status", "--summary"]);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(out.lines().count(), 1, "one line: {out}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn status_summary_says_what_is_wrong_and_what_it_could_not_tell() {
    let f = Fake::new("summary");
    f.host();
    let v = summary(&f);
    assert_eq!(v["schema"], 1);
    assert_eq!((&v["runners"], &v["busy"]), (&1.into(), &1.into()), "{v}");
    assert_eq!(v["faults"], serde_json::json!([]), "{v}");
    assert_eq!(v["undetermined"], serde_json::json!([]), "{v}");
    assert_eq!(v["reboot_pending"], false);
    assert!(v["next_window"].as_i64().is_some(), "{v}");
    let (_, json, _) = f.run(&["--root", &root_arg(&f), "status", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["reboot_pending"], false);

    // a reboot waits: the same in the summary, the JSON and the display
    f.write("var/run/reboot-required", "");
    assert_eq!(summary(&f)["reboot_pending"], true);
    let (_, json, _) = f.run(&["--root", &root_arg(&f), "status", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["reboot_pending"], true);
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(out.contains("a reboot is pending"), "{out}");

    // the journal cannot be read (an account outside systemd-journal and adm)
    f.tool("journalctl", "echo 'insufficient permissions' >&2; exit 1");
    let v = summary(&f);
    assert_eq!(v["busy"], serde_json::Value::Null, "{v}");
    assert_eq!(v["faults"], serde_json::json!([]), "{v}");

    // a runner between two jobs is no fault, a failed one is
    f.tool(
        "systemctl",
        "printf 'ActiveState=activating\nSubState=auto-restart\nResult=success\n'",
    );
    assert_eq!(summary(&f)["faults"], serde_json::json!([]));
    let (code, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert_eq!(code, 0, "{out}");
    f.tool(
        "systemctl",
        "printf 'ActiveState=failed\nSubState=failed\nResult=exit-code\n'",
    );
    assert_eq!(
        summary(&f)["faults"],
        serde_json::json!(["example/paper-2026 #1 failed"])
    );
    let (code, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert_eq!(code, 1, "{out}");
    // systemd does not answer: not known, and not well
    f.tool("systemctl", "echo 'no bus' >&2; exit 1");
    let v = summary(&f);
    assert_eq!(v["faults"], serde_json::json!([]), "{v}");
    assert!(
        v["undetermined"][0].as_str().unwrap().contains("no bus"),
        "{v}"
    );
    // a runner with a record and no unit is not one that was removed
    f.write("etc/runyard/instances/example.draft.1.json", "{}");
    assert_eq!(
        summary(&f)["faults"],
        serde_json::json!(["example/draft #1 not installed"])
    );
}

#[test]
fn status_summary_names_an_interrupted_update_once() {
    let f = Fake::new("summary-left");
    f.host();
    f.tool(
        "systemctl",
        "printf 'ActiveState=inactive\nSubState=dead\n'",
    );
    f.write(
        "var/lib/runyard/maintenance/state",
        "updating since 2026-12-11 09:00:00Z\npid 999999999\n",
    );
    f.write(
        "var/lib/runyard/maintenance/drained",
        &format!("{PAPER_UNIT}\n"),
    );
    let v = summary(&f);
    assert_eq!(
        v["faults"],
        serde_json::json!(["an update was interrupted"]),
        "{v}"
    );
    assert_eq!(v["maintenance"], serde_json::Value::Null);
}

#[test]
fn status_all_has_a_line_for_every_host_whatever_one_of_them_does() {
    let f = Fake::new("status-all");
    f.host();
    f.write("var/run/reboot-required", "");
    let file = f.dir.join("home/.config/runyard/runyard.toml");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let hosts = |names: &[&str]| {
        let tables: String = names.iter().map(|n| format!("[hosts.{n}]\n")).collect();
        fs::write(&file, format!("status-timeout = 3\n{tables}")).unwrap();
    };
    let well = r#"{"schema":1,"runners":4,"busy":1,"maintenance":null,"faults":[],"undetermined":[],"reboot_pending":false,"os_update":true,"next_window":null}"#;
    f.tool(
        "ssh",
        &format!(
            r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
while [ "$1" != -- ]; do shift; done
case "$2" in
  host-a) echo 'a line of the login shell'; echo '{well}' ;;
  host-b) exec {bin} --root {root} status --summary ;;
  host-c) echo '{{"schema":2}}' ;;
  host-d) echo 'ssh: connect to host host-d port 22: Connection refused' >&2; exit 255 ;;
  host-e) echo "error: unexpected argument '--summary' found" >&2; echo 'For more information' >&2; exit 2 ;;
  host-f) exec sleep 30 ;;
  host-g) echo 'sh: 1: runyard: not found' >&2; exit 127 ;;
esac"#,
            bin = env!("CARGO_BIN_EXE_runyard"),
            root = root_arg(&f),
        ),
    );
    hosts(&[
        "host-a", "host-b", "host-c", "host-d", "host-e", "host-f", "host-g",
    ]);
    let start = std::time::Instant::now();
    let (code, out, err) = f.run_dev(&["status", "--all"]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(start.elapsed().as_secs() < 20, "asked at the same time");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 7, "{out}");
    assert_eq!(lines[0], "ok host-a  4 runners, 1 busy");
    assert!(
        lines[1].starts_with("!! host-b  reboot pending, next window "),
        "{out}"
    );
    assert!(
        lines[2].starts_with("?? host-c  unknown: its runyard answers in another form"),
        "{out}"
    );
    assert_eq!(lines[3], "XX host-d  unreachable: connection refused");
    assert_eq!(
        lines[4],
        "?? host-e  unknown: its runyard is too old for this list"
    );
    assert_eq!(lines[5], "XX host-f  unreachable: no answer within 3 s");
    assert_eq!(
        lines[6],
        "?? host-g  unknown: runyard is not installed there"
    );
    // nothing is asked that could wait for a password
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        calls.contains("BatchMode=yes") && calls.contains("ConnectTimeout=3"),
        "{calls}"
    );
    assert!(!calls.contains("sudo"), "{calls}");

    // a pending reboot is done by the host itself: nothing is wrong
    hosts(&["host-a", "host-b"]);
    assert_eq!(f.run_dev(&["status", "--all"]).0, 0);

    let (code, _, err) = f.run_dev(&["status", "--all", "--host", "host-a"]);
    assert_eq!(code, 2);
    assert!(err.contains("cannot be used with"), "{err}");
    fs::write(&file, "status-timeout = 0\n[hosts.host-a]\n").unwrap();
    let (code, _, err) = f.run_dev(&["status", "--all"]);
    assert_eq!(code, 2);
    assert!(err.contains("status-timeout must be 1 to 600"), "{err}");
}

#[test]
fn doctor_fails_when_a_resident_role_is_down_or_its_look_is_old() {
    let f = Fake::new("doctor-roles");
    f.host();
    let roles = |f: &Fake| {
        let (_, out, err) = f.run(&["--root", &root_arg(f), "doctor", "--json", "--offline"]);
        let v: serde_json::Value =
            serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
        let c = v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "roles")
            .cloned()
            .unwrap();
        (
            c["level"].as_str().unwrap().to_string(),
            c["detail"].as_str().unwrap().to_string(),
        )
    };
    // runyard-scout does not run
    f.tool(
        "systemctl",
        r#"case "$1" in
  show) printf 'ActiveState=active\nSubState=running\n' ;;
  is-enabled) echo enabled ;;
  is-active) case "$2" in runyard-scout.service) echo failed ;; *) echo active ;; esac ;;
esac"#,
    );
    let (level, detail) = roles(&f);
    assert_eq!(level, "fail", "{detail}");
    assert!(
        detail.contains("runyard-scout.service is failed"),
        "{detail}"
    );
    // all run, but runyard-observe has written no look
    f.tool(
        "systemctl",
        r#"case "$1" in
  show) printf 'ActiveState=active\nSubState=running\n' ;;
  is-enabled) echo enabled ;;
  is-active) echo active ;;
esac"#,
    );
    let (level, detail) = roles(&f);
    assert_eq!(level, "fail", "{detail}");
    assert!(detail.contains("has written no look"), "{detail}");
    // a fresh look
    let seats = f.root().join("run/runyard-seats");
    fs::create_dir_all(&seats).unwrap();
    fs::write(seats.join("observation.json"), "{}").unwrap();
    let (level, detail) = roles(&f);
    assert_eq!(level, "ok", "{detail}");
    assert!(
        detail.contains("runyard-master, runyard-observe, runyard-scout running"),
        "{detail}"
    );
}

#[test]
fn doctor_json_has_a_schema_the_checks_and_their_counts() {
    let f = Fake::new("doctor-json");
    f.host();
    let (_, out, err) = f.run(&["--root", &root_arg(&f), "doctor", "--json", "--offline"]);
    let v: serde_json::Value =
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
    assert_eq!(v["schema"], 1);
    let checks = v["checks"].as_array().unwrap();
    let os = checks.iter().find(|c| c["name"] == "os").unwrap();
    assert_eq!(os["level"], "ok");
    let skipped = checks.iter().filter(|c| c["level"] == "skip").count();
    assert_eq!(v["counts"]["skip"], skipped);
    let (code, _, err) = f.run(&["--root", &root_arg(&f), "doctor", "--json", "--plain"]);
    assert_eq!(code, 2, "{err}");
}

#[test]
fn doctor_reports_each_check() {
    let f = Fake::new("doctor");
    f.host();
    let (code, out, err) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[OK     ] os"), "{out}{err}");
    assert!(
        out.contains("Ubuntu 26.04.1 LTS (the release runyard supports)"),
        "{out}"
    );
    assert!(out.contains("CPU 52 C"), "{out}");
    assert!(out.contains("[SKIP   ] network"), "{out}");
    assert!(out.contains("clock synchronized; time zone UTC"), "{out}");
    assert!(
        out.contains("registered to example/paper-2026 as host-a-1"),
        "{out}"
    );
    assert!(
        out.contains("actions-runner/.env is as registered"),
        "{out}"
    );
    // a removed instance (files kept) is a warning with the command that deletes it, not a failure
    assert!(out.contains("[WARN   ] runner example/draft #1"), "{out}");
    assert!(
        out.contains("runyard remove example.draft.1 --purge"),
        "{out}"
    );
    assert!(!out.contains("[FAIL"), "{out}");
    assert_eq!(code, 0, "{out}");
}

#[test]
fn doctor_says_which_read_tokens_a_host_lacks() {
    let f = Fake::new("doctor-tokens");
    f.host();
    let run = || f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    // none: a warning, not a failure, with what follows from it and the command
    let (code, out, _) = run();
    assert!(
        out.contains("[WARN   ] read tokens") && out.contains("none on this host"),
        "{out}"
    );
    assert!(out.contains("installs no new runyard by itself"), "{out}");
    assert!(out.contains("runyard token set OWNER --host "), "{out}");
    assert_eq!(code, 0, "{out}");
    // one for another owner than the host serves: that owner is named
    f.write(
        "etc/runyard/instances/example.paper-2026.1.json",
        "{\"url\":\"https://github.com/example/paper-2026\"}\n",
    );
    f.write("etc/runyard/tokens/other", "x\n");
    let (_, out, _) = run();
    assert!(
        out.contains("[WARN   ] read tokens") && out.contains("for other, but none for example"),
        "{out}"
    );
    f.write("etc/runyard/tokens/example", "x\n");
    let (_, out, _) = run();
    assert!(out.contains("[OK     ] read tokens"), "{out}");
    assert!(out.contains("for example, other"), "{out}");
}

#[test]
fn doctor_flags_wrong_os_and_missing_hooks_and_heat() {
    let f = Fake::new("doctor-bad");
    f.host();
    f.write(
        "etc/os-release",
        "ID=ubuntu\nVERSION_ID=\"24.04\"\nPRETTY_NAME=\"Ubuntu 24.04.3 LTS\"\n",
    );
    fs::remove_file(f.root().join("opt/runyard/hooks/job-completed.sh")).unwrap();
    f.write("sys/class/hwmon/hwmon2/temp2_input", "97000\n");
    f.write("var/run/reboot-required", "");
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[FAIL   ] os"), "{out}");
    assert!(out.contains("runyard supports Ubuntu 26.04"), "{out}");
    assert!(out.contains("[FAIL   ] hook job-completed.sh"), "{out}");
    assert!(out.contains("[FAIL   ] temperature"), "{out}");
    assert!(out.contains("a reboot is required"), "{out}");
}

#[test]
fn doctor_says_when_it_cannot_determine() {
    let f = Fake::new("doctor-unknown");
    f.host();
    fs::remove_dir_all(f.root().join("sys")).unwrap();
    f.tool("timedatectl", "echo 'Failed to connect to bus' >&2; exit 1");
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[UNKNOWN] temperature"), "{out}");
    assert!(
        out.contains("could not determine (no coretemp or x86_pkg_temp sensor found)"),
        "{out}"
    );
    assert!(
        out.contains("could not determine: Failed to connect to bus"),
        "{out}"
    );
}

#[test]
fn add_and_remove_refuse_a_fake_root() {
    let f = Fake::new("refuse");
    f.host();
    let (code, _, err) = f.run(&["--root", &root_arg(&f), "add", "o/r", "--reregister"]);
    assert_eq!(code, 2);
    assert!(err.contains("cannot be used with --root"), "{err}");
    let (code, _, err) = f.run(&["--root", &root_arg(&f), "remove", "paper", "--yes"]);
    assert_eq!(code, 2);
    assert!(err.contains("cannot be used with --root"), "{err}");
}

/// A repository gets runners from the declaration and sync; `add` is what sync runs on a host.
#[test]
fn a_person_adds_repositories_by_the_declaration() {
    let f = Fake::new("add-by-sync");
    for args in [&["add", "o/r"][..], &["add", "o/r", "--host", "host-a"][..]] {
        let (code, _, err) = f.run(args);
        assert_eq!(code, 2, "{args:?}: {err}");
        assert!(
            err.contains("add it to serve in runyard.toml, then run runyard sync"),
            "{args:?}: {err}"
        );
    }
}

#[test]
fn bad_targets_are_rejected() {
    let f = Fake::new("targets");
    let (code, _, err) = f.run(&["--host", "h", "add", "not-a-repo", "--reregister"]);
    assert_eq!(code, 2);
    assert!(err.contains("expected <owner>/<repo>"), "{err}");
}

/// --host: the token comes from gh, goes to the host on stdin, and never appears in any argument.
#[test]
fn remote_add_keeps_the_token_off_command_lines() {
    let f = Fake::new("remote");
    let log = f.dir.join("calls.log");
    f.tool(
        "gh",
        &format!(
            r#"echo "gh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *registration-token*) echo {TOKEN} ;;
  "variable set"*) exit 0 ;;
  *) exit 1 ;;
esac"#
        ),
    );
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *mktemp*) cat > "$FAKE_DIR/uploaded"; printf /dev/shm/runyard-token.ABCDEFGH ;;
esac
exit 0"#,
    );
    let (code, out, err) = f.run(&[
        "--host",
        "host-a",
        "add",
        "example/paper-2026",
        "--instance",
        "paper",
        "--reregister",
        "--set-runs-on",
    ]);
    assert_eq!(code, 0, "{out}{err}");
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains(TOKEN),
        "token leaked into a command line:\n{calls}"
    );
    assert_eq!(
        fs::read_to_string(f.dir.join("uploaded")).unwrap().trim(),
        TOKEN
    );
    assert!(
        calls
            .contains("gh api -X POST repos/example/paper-2026/actions/runners/registration-token"),
        "{calls}"
    );
    assert!(
        calls.contains("ssh -t -o LogLevel=ERROR -- host-a sudo runyard add example/paper-2026 --instance paper --reregister --token-file /dev/shm/runyard-token.ABCDEFGH"),
        "{calls}"
    );
    assert!(
        calls.contains("rm -f /dev/shm/runyard-token.ABCDEFGH"),
        "{calls}"
    );
    assert!(calls.contains(r#"gh variable set CI_RUNS_ON --repo example/paper-2026 --body ["self-hosted","Linux","X64","runyard"]"#), "{calls}");
    assert!(out.contains("its jobs now go to the lab runner"), "{out}");
}

#[test]
fn remote_add_falls_back_to_the_host_prompt_without_gh_token() {
    let f = Fake::new("remote-nogh");
    f.tool("gh", "echo 'HTTP 403: Must have admin rights' >&2; exit 1");
    f.tool("ssh", r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"; exit 0"#);
    let (code, out, err) = f.run(&[
        "--host",
        "host-a",
        "add",
        "o/r",
        "--instance",
        "x",
        "--reregister",
    ]);
    assert_eq!(code, 0, "{err}");
    // a warning (said with the rest), and the host asks
    assert!(
        out.contains("HTTP 403: Must have admin rights"),
        "{out}{err}"
    );
    assert!(out.contains("the host will ask for it"), "{out}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(!calls.contains("--token-file"), "{calls}");
    assert!(!calls.contains("mktemp"), "{calls}");
}

#[test]
fn remote_remove_uses_the_host_record() {
    let f = Fake::new("remote-rm");
    f.tool(
        "gh",
        &format!(r#"echo "gh $*" >> "$FAKE_DIR/calls.log"; case "$*" in *remove-token*) echo {TOKEN} ;; *) exit 1 ;; esac"#),
    );
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *"cat /etc/runyard/instances/paper.json"*) echo '{"url":"https://github.com/o/paper-repo"}' ;;
  *mktemp*) cat > /dev/null; printf /dev/shm/runyard-token.ZZZZZZZZ ;;
esac"#,
    );
    let (code, _, err) = f.run(&["--host", "host-a", "remove", "paper", "--purge"]);
    assert_eq!(code, 0, "{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        calls.contains("repos/o/paper-repo/actions/runners/remove-token"),
        "{calls}"
    );
    assert!(
        calls.contains(
            "sudo runyard remove paper --purge --token-file /dev/shm/runyard-token.ZZZZZZZZ"
        ),
        "{calls}"
    );
    assert!(!calls.contains(TOKEN), "{calls}");
}

#[test]
fn remote_remove_releases_ci_runs_on_only_when_no_runner_is_left() {
    for (left, deleted) in [("0", true), ("1", false)] {
        let f = Fake::new(&format!("remote-rm-vars-{left}"));
        f.tool(
            "gh",
            &format!(
                r#"echo "gh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *remove-token*) echo {TOKEN} ;;
  *"actions/runners --jq"*) echo {left} ;;
  "variable delete CI_RUNS_ON --repo o/paper-repo") exit 0 ;;
  *) exit 1 ;;
esac"#
            ),
        );
        f.tool(
            "ssh",
            r#"case "$*" in
  *"cat /etc/runyard/instances/paper.json"*) echo '{"url":"https://github.com/o/paper-repo"}' ;;
  *mktemp*) cat > /dev/null; printf /dev/shm/runyard-token.ZZZZZZZZ ;;
esac"#,
        );
        let (code, out, err) = f.run(&["--host", "host-a", "remove", "paper", "--yes"]);
        assert_eq!(code, 0, "{err}");
        let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
        assert_eq!(
            calls.contains("variable delete CI_RUNS_ON --repo o/paper-repo"),
            deleted,
            "{calls}"
        );
        if deleted {
            assert!(out.contains("deleted its variable CI_RUNS_ON"), "{out}");
        } else {
            assert!(out.contains("CI_RUNS_ON is kept"), "{out}");
        }
    }
}

#[test]
fn doctor_warns_about_leftovers_in_admin_homes() {
    let f = Fake::new("leftovers");
    f.host();
    f.write("etc/group", "sudo:x:27:operator\nadm:x:4:operator\n");
    f.write(
        "etc/passwd",
        "operator:x:1000:1000::/home/operator:/bin/bash\n",
    );
    f.write(
        "home/operator/.julia/compiled/v1.13/x.ji",
        &"x".repeat(3 << 20),
    );
    f.write("home/operator/.bashrc", "");
    f.write("home/operator/.cache/motd.legal-displayed", "");
    f.write(
        "var/tmp/runyard-scratch.0011223344aa/.runyard-scratch-pid",
        "999999999",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[WARN   ] admin home operator"), "{out}");
    assert!(out.contains("~/.julia (3 MiB)"), "{out}");
    assert!(
        !out.contains("~/.cache"),
        "a near-empty ~/.cache must not be reported: {out}"
    );
    assert!(out.contains("[WARN   ] scratch"), "{out}");
    fs::remove_dir_all(f.root().join("home/operator/.julia")).unwrap();
    fs::remove_dir_all(f.root().join("var/tmp/runyard-scratch.0011223344aa")).unwrap();
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[OK     ] admin home operator"), "{out}");
    assert!(out.contains("[OK     ] scratch"), "{out}");
}

#[test]
fn scratch_runs_a_command_and_deletes_everything() {
    let f = Fake::new("scratch");
    let base = f.dir.join("base");
    fs::create_dir_all(&base).unwrap();
    let script = "mkdir -p \"$JULIA_DEPOT_PATH/compiled\" \"$GOMODCACHE/m\" && echo data > \"$JULIA_DEPOT_PATH/compiled/x\" \
                  && chmod 555 \"$GOMODCACHE/m\" && echo \"home=$HOME\" && echo \"tmp=$TMPDIR\" && exit 3";
    let (code, out, err) = f.run(&[
        "scratch",
        "--dir",
        &base.display().to_string(),
        "--",
        "sh",
        "-c",
        script,
    ]);
    assert_eq!(
        code, 3,
        "exit status of the command is passed through: {out}{err}"
    );
    assert!(
        out.contains(&format!("home={}/runyard-scratch.", base.display())),
        "{out}"
    );
    assert!(err.contains("deleted"), "{err}");
    assert_eq!(
        fs::read_dir(&base).unwrap().count(),
        0,
        "scratch directory left behind"
    );
}

#[test]
fn scratch_removes_leftovers_of_dead_sessions() {
    let f = Fake::new("scratch-stale");
    let base = f.dir.join("base");
    let stale = base.join("runyard-scratch.deadbeef0000");
    fs::create_dir_all(stale.join("home/.julia")).unwrap();
    fs::write(stale.join(".runyard-scratch-pid"), "999999999").unwrap();
    let live = base.join("runyard-scratch.a11ve0000000");
    fs::create_dir_all(&live).unwrap();
    fs::write(
        live.join(".runyard-scratch-pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    let (code, _, err) = f.run(&[
        "scratch",
        "--dir",
        &base.display().to_string(),
        "--",
        "true",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(!stale.exists(), "{err}");
    assert!(
        live.exists(),
        "a running session's directory must not be touched"
    );
    assert!(err.contains("left by an earlier session"), "{err}");
}

#[test]
fn start_is_passed_to_the_host_and_refuses_a_fake_root() {
    let f = Fake::new("start");
    f.host();
    let (code, _, err) = f.run(&["--root", &root_arg(&f), "start"]);
    assert_eq!(code, 2);
    assert!(err.contains("cannot be used with --root"), "{err}");
    f.tool("ssh", r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"; exit 0"#);
    let (code, _, err) = f.run(&["--host", "host-a", "start", "paper"]);
    assert_eq!(code, 0, "{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        calls.contains("ssh -t -o LogLevel=ERROR -- host-a sudo runyard start paper"),
        "{calls}"
    );
}

#[test]
fn doctor_explains_unsynchronized_clock() {
    let f = Fake::new("ntp");
    f.host();
    f.tool(
        "timedatectl",
        "printf 'Timezone=UTC\\nNTP=no\\nNTPSynchronized=no\\n'",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("sudo timedatectl set-ntp true"), "{out}");
    f.tool(
        "timedatectl",
        "printf 'Timezone=UTC\\nNTP=yes\\nNTPSynchronized=no\\n'",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(
        out.contains("may block NTP (UDP 123) or NTS (TCP 4460)"),
        "{out}"
    );
}

#[test]
fn init_prepares_a_host_in_order() {
    let f = Fake::new("init");
    f.tool("ssh-add", "exit 0");
    f.tool(
        "ssh-copy-id",
        r#"echo "ssh-copy-id $*" >> "$FAKE_DIR/calls.log""#,
    );
    // key login fails the first time, so ssh-copy-id must run
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *"-- host-a true") exit 255 ;;
  *"cat > "*) cat > /dev/null ;;
esac
exit 0"#,
    );
    // a development build gives the host the published development build of its commit
    f.published_dev();
    let (code, out, err) = f.run_dev(&["--host", "host-a", "init"]);
    assert_eq!(code, 0, "{out}{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert!(lines[0].contains("BatchMode=yes"), "{calls}");
    assert!(lines[1].starts_with("ssh-copy-id host-a"), "{calls}");
    assert!(
        lines[2].starts_with("ssh -o BatchMode=yes -o ConnectTimeout=30 -A -T -- host-a set -eu"),
        "{calls}"
    );
    assert!(
        calls.contains(&format!(
            "git clone -q {}.git",
            env!("CARGO_PKG_REPOSITORY")
        )),
        "{calls}"
    );
    assert!(out.contains("checked (SHA-256) and copied"), "{out}");
    assert!(calls.contains("--prebuilt"), "{calls}");
    assert!(calls.contains("api.github.com/meta"), "{calls}");
    let last = calls.lines().rfind(|l| l.starts_with("ssh ")).unwrap();
    assert!(
        last.contains("ssh -t -o LogLevel=ERROR -- host-a sudo sh -c \"bash /opt/runyard/src/host/run-update.sh"),
        "{calls}"
    );
    // doctor runs in the same sudo: the password is asked once, however long the update waits
    assert!(
        last.contains("; echo; runyard doctor || exit 91\"") && last.matches("sudo").count() == 1,
        "{calls}"
    );
    assert!(
        !last.contains(" -A "),
        "agent forwarding must be limited to the git step: {last}"
    );
    assert!(out.contains("host-a is ready"), "{out}");
}

#[test]
fn a_new_host_gets_its_checkout_directory_where_sudo_can_ask() {
    // The fetch runs without a terminal and must not wait on sudo: when the directory needs root,
    // it says so, runyard creates it in a session of its own (ssh -t, prompt visible), and
    // fetches again.
    let f = Fake::new("init-newdir");
    f.tool("ssh-add", "exit 0");
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *"set -eu"*)
    if [ -e "$FAKE_DIR/dir-made" ]; then echo "RUNYARD-FETCH cloned at abc1234 First"; echo "RUNYARD-STATE a none"; exit 0; fi
    echo "RUNYARD-NEEDS-DIR"; exit 3 ;;
  *"sudo install -d"*) touch "$FAKE_DIR/dir-made"; exit 0 ;;
  *"cat > "*) cat > /dev/null ;;
esac
exit 0"#,
    );
    f.published_dev();
    let (code, out, err) = f.run_dev(&["--host", "host-a", "init"]);
    assert_eq!(code, 0, "{out}{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    let fetches: Vec<&str> = calls.lines().filter(|l| l.contains("set -eu")).collect();
    assert_eq!(fetches.len(), 2, "{calls}");
    assert!(
        fetches
            .iter()
            .all(|l| l.starts_with("ssh -o BatchMode=yes -o ConnectTimeout=30 -A -T -- ")),
        "{calls}"
    );
    let make = calls
        .lines()
        .find(|l| l.contains("sudo install -d"))
        .unwrap();
    assert!(
        make.starts_with("ssh -t -o LogLevel=ERROR -- host-a sudo install -d"),
        "{make}"
    );
    assert!(make.ends_with("/opt/runyard/src"), "{make}");
    assert!(out.contains("sudo may ask for your password"), "{out}");
    assert!(out.contains("runyard source cloned at abc1234"), "{out}");
}

#[test]
fn init_stops_without_a_key_in_the_agent() {
    let f = Fake::new("init-noagent");
    f.tool("ssh-add", "exit 1");
    f.tool("ssh", r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"; exit 0"#);
    f.published_dev();
    let url = "git@github.com:example/runyard.git";
    let (code, _, err) = f.run_dev(&["--host", "host-a", "init", "--repo-url", url]);
    assert_eq!(code, 2);
    assert!(err.contains("ssh-agent holds no key"), "{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(!calls.contains("-A"), "{calls}");
}

#[test]
fn init_needs_host() {
    let f = Fake::new("init-local");
    let (code, _, err) = f.run(&["init"]);
    assert_eq!(code, 2);
    assert!(err.contains("runyard init --host <name>"), "{err}");
}

#[test]
fn add_has_no_count_of_its_own() {
    // the number of runners follows the host's seats (0.21): no second setting beside them
    let f = Fake::new("add-count");
    for args in [
        &["add", "acme/x", "--count", "2"][..],
        &["add", "acme/x", "--count", "2", "--host", "host-a"][..],
    ] {
        let (code, _, err) = f.run(args);
        assert_eq!(code, 2, "{args:?}: {err}");
        assert!(
            err.contains(
                "--count 2: since 0.21 a repository gets as many runners as the host has seats"
            ),
            "{args:?}: {err}"
        );
    }
}

#[test]
fn doctor_fails_on_clock_skew_against_github() {
    let f = Fake::new("skew");
    f.host();
    // GitHub's Date header says it is 9 hours earlier than this machine thinks (RTC in local time).
    f.tool(
        "curl",
        r#"case "$*" in
  *-sSI*) printf 'HTTP/2 200\r\ndate: %s\r\n\r\n' "$(date -u -d '-9 hours' '+%a, %d %b %Y %H:%M:%S GMT')" ;;
  *) printf 200 ;;
esac"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(out.contains("[FAIL   ] clock vs GitHub"), "{out}");
    assert!(out.contains("9h 00m ahead of GitHub"), "{out}");
    f.tool(
        "curl",
        r#"printf 'HTTP/2 200\r\nDate: %s\r\n\r\n' "$(date -u '+%a, %d %b %Y %H:%M:%S GMT')""#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(out.contains("[OK     ] clock vs GitHub"), "{out}");
}

#[test]
fn one_answer_of_github_a_minute_old_does_not_fail_the_clock() {
    // api.github.com can answer with a Date a minute old (64 s in CI on 2026-12-21): the first
    // answer here is that one, the others are right
    let f = Fake::new("stale-date");
    f.host();
    f.tool(
        "curl",
        r#"case "$*" in
  *-sSI*)
    n=$(cat "$FAKE_DIR/curl-n" 2>/dev/null || echo 0); echo $((n + 1)) > "$FAKE_DIR/curl-n"
    if [ "$n" = 0 ]; then at='-64 seconds'; else at='now'; fi
    printf 'HTTP/2 200\r\ndate: %s\r\n\r\n' "$(date -u -d "$at" '+%a, %d %b %Y %H:%M:%S GMT')" ;;
  *) printf 200 ;;
esac"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(out.contains("[OK     ] clock vs GitHub"), "{out}");
    // the clock is still refused when most answers say it is off
    f.tool(
        "curl",
        r#"case "$*" in
  *-sSI*)
    n=$(cat "$FAKE_DIR/curl-n2" 2>/dev/null || echo 0); echo $((n + 1)) > "$FAKE_DIR/curl-n2"
    if [ "$n" = 0 ]; then at='now'; else at='-64 seconds'; fi
    printf 'HTTP/2 200\r\ndate: %s\r\n\r\n' "$(date -u -d "$at" '+%a, %d %b %Y %H:%M:%S GMT')" ;;
  *) printf 200 ;;
esac"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(out.contains("[FAIL   ] clock vs GitHub"), "{out}");
}

#[test]
fn doctor_and_status_explain_a_rejected_runner() {
    let f = Fake::new("rejected");
    f.host();
    f.tool(
        "systemctl",
        r#"case "$1" in
  show) printf 'ActiveState=inactive\nSubState=dead\n' ;;
  is-active) echo active ;;
esac"#,
    );
    f.tool(
        "journalctl",
        r#"cat <<'LOG'
Started running service
√ Connected to GitHub
Failed to create a session. The runner registration has been deleted from the server, please re-configure.
Runner listener exited with error code 1
LOG"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("GitHub rejected its sign-in"), "{out}");
    // registered again by sync, from the declaration; started by hand only if GitHub has it
    assert!(out.contains("runyard sync registers it again"), "{out}");
    assert!(
        out.contains("sudo runyard start example.paper-2026.1"),
        "{out}"
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(out.contains("sign-in rejected by GitHub"), "{out}");
    assert!(out.contains("runyard sync registers it again"), "{out}");
}

#[test]
fn reregister_is_passed_to_the_host() {
    let f = Fake::new("rereg");
    f.tool("gh", "exit 1");
    f.tool("ssh", r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"; exit 0"#);
    let (code, _, err) = f.run(&[
        "--host",
        "host-a",
        "add",
        "o/r",
        "--instance",
        "x",
        "--reregister",
    ]);
    assert_eq!(code, 0, "{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        calls.contains("sudo runyard add o/r --instance x --reregister"),
        "{calls}"
    );
}

#[test]
fn doctor_accepts_blocked_ntp_when_the_clock_is_right() {
    let f = Fake::new("ntp-fallback");
    f.host();
    f.tool(
        "timedatectl",
        "printf 'Timezone=UTC\\nNTP=yes\\nNTPSynchronized=no\\nLocalRTC=no\\n'",
    );
    f.tool(
        "curl",
        r#"case "$*" in
  *-sSI*) printf 'HTTP/2 200\r\ndate: %s\r\n\r\n' "$(date -u '+%a, %d %b %Y %H:%M:%S GMT')" ;;
  *) printf 200 ;;
esac"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(out.contains("[WARN   ] time"), "{out}");
    assert!(out.contains("kept by the HTTPS fallback"), "{out}");
    assert!(out.contains("[OK     ] clock vs GitHub"), "{out}");
    // offline: the clock cannot be compared, so not being synchronized stays a failure
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[FAIL   ] time"), "{out}");
}

#[test]
fn doctor_pretty_output_groups_and_folds() {
    let f = Fake::new("pretty");
    f.host();
    f.tool(
        "timedatectl",
        "printf 'Timezone=UTC\\nNTP=yes\\nNTPSynchronized=no\\nLocalRTC=no\\n'",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--offline"]);
    println!("{out}");
    for sec in ["System", "Resources", "Network", "Time", "Runners"] {
        assert!(
            out.lines().any(|l| l == sec),
            "section {sec} missing:\n{out}"
        );
    }
    // a healthy runner is folded into one line; the broken one shows its problems only
    let paper: Vec<&str> = out
        .lines()
        .filter(|l| l.contains(" example/paper-2026 #1"))
        .collect();
    assert_eq!(paper.len(), 1, "{out}");
    assert!(paper[0].contains("example/paper-2026"), "{out}");
    assert!(
        out.lines()
            .any(|l| l.contains(" example/draft #1") && l.contains("not registered")),
        "{out}"
    );
    // guidance goes to an indented second line
    assert!(out.contains("\n      "), "{out}");
    assert!(
        out.trim_end().lines().last().unwrap().contains("failure"),
        "{out}"
    );
    // no color codes when not on a terminal
    assert!(!out.contains('\x1b'), "{out}");
    let (_, verbose, _) = f.run(&["--root", &root_arg(&f), "doctor", "--offline", "--verbose"]);
    assert!(
        verbose
            .lines()
            .filter(|l| l.contains(" example/paper-2026 #1"))
            .count()
            >= 3,
        "{verbose}"
    );
}

#[test]
fn a_hosts_doctor_is_laid_out_here_as_it_is_there() {
    let f = Fake::new("doctor-events");
    f.host();
    let (_, events, _) = f.run(&["--root", &root_arg(&f), "doctor", "--offline", "--events"]);
    for l in events.lines() {
        let v: serde_json::Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"));
        assert!(v["event"].is_string(), "{l}");
    }
    assert!(events.contains(r#""event":"check""#), "{events}");
    assert!(
        events
            .lines()
            .last()
            .unwrap()
            .contains(r#""event":"verdict""#),
        "{events}"
    );
    // the host answers with those events, over ssh
    f.write("doctor.jsonl", &events);
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"; cat "$FAKE_DIR/root/doctor.jsonl""#,
    );
    let (_, here, err) = f.run(&["--host", "host-a", "doctor", "--offline"]);
    let (_, there, _) = f.run(&["--root", &root_arg(&f), "doctor", "--offline"]);
    // laid out here, a command for the host is the one run here (--host and the machine's name);
    // read there, the one run there
    let here_cmd = "runyard remove example.draft.1 --purge --host ";
    assert!(here.contains(here_cmd), "{here}");
    assert!(
        there.contains("sudo runyard remove example.draft.1 --purge"),
        "{there}"
    );
    let as_there: String = here
        .lines()
        .map(|l| match l.find(here_cmd) {
            Some(i) => format!("{}sudo runyard remove example.draft.1 --purge", &l[..i]),
            None => l.to_string(),
        })
        .map(|l| l + "\n")
        .collect();
    assert_eq!(as_there, there, "{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    // a host whose runyard does not know --events is asked for its own output
    assert!(
        calls.contains("runyard doctor --events --help")
            && calls.contains("then sudo runyard doctor --events --offline; else sudo runyard doctor --offline; fi"),
        "{calls}"
    );
}

#[test]
fn status_shows_a_drain_in_progress() {
    let f = Fake::new("drain-status");
    f.host();
    f.tool(
        "systemctl",
        r#"case "$1" in
  show) printf 'ActiveState=inactive\nSubState=dead\n' ;;
  is-active) echo inactive ;;
esac"#,
    );
    f.write(
        "var/lib/runyard/maintenance/state",
        "updating since 2026-12-11 09:00:00Z\npid 4321\n",
    );
    f.write(
        "proc/4321/cmdline",
        "bash\0/opt/runyard/src/host/bootstrap.sh\0",
    );
    f.write(
        "var/lib/runyard/maintenance/drained",
        &format!("{PAPER_UNIT}\n"),
    );
    let (_, out, err) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(
        out.contains("maintenance: updating since 2026-12-11 09:00:00Z"),
        "{out}{err}"
    );
    assert!(out.contains("stopped for update"), "{out}");
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["maintenance"], "updating since 2026-12-11 09:00:00Z");
    assert_eq!(v["runners"][0]["service"], "stopped for update");
}

#[test]
fn update_dev_names_a_build_by_its_commit() {
    let f = Fake::new("update-dev-commit");
    f.published_dev();
    let (code, _, err) = f.run_dev(&["update", "--dev", "abc123"]);
    assert_ne!(code, 0);
    assert!(err.contains("12 hexadecimal digits or more"), "{err}");
    // a build that is not (or no longer) published: nothing is installed
    let (code, _, err) = f.run_dev(&["update", "--dev", "0123456789abcdef"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("no development build dev-0123456789ab is published")
            && err.contains("runyard update --dev"),
        "{err}"
    );
}

#[test]
fn update_builds_nothing_here() {
    // runyard 0.20 built a development build from a checkout here (--dev --repo-dir)
    let f = Fake::new("update-nocheckout");
    let missing = f.dir.join("nope").display().to_string();
    let (code, _, err) = f.run(&["update", "--dev", "--repo-dir", &missing]);
    assert_eq!(code, 2);
    assert!(err.contains("unexpected argument '--repo-dir'"), "{err}");
}

#[test]
fn doctor_and_status_show_job_slots() {
    let f = Fake::new("slots");
    f.host();
    // the seats are the limit (0.19): one runner holds one of the 2 (max-concurrent-jobs auto,
    // 0.23: the host's 19 GiB have room for 4 jobs, its 2 CPUs for 2)
    f.write("proc/cpuinfo", "processor\t: 0\nprocessor\t: 1\n");
    f.write(
        "run/runyard-seats/seat.runyard-runner@example.paper-2026.1.service",
        "12.000\n",
    );
    let (_, out, err) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[OK     ] seats held"), "{out}{err}");
    assert!(
        out.contains("1 of 2 (max-concurrent-jobs auto: from this host's memory and CPUs); a runner holding a seat is online and may take a job"),
        "{out}"
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(out.contains("seats held: 1 of 2"), "{out}");
    // a free seat held back: said with the reason, a warning once it lasts
    f.write(
        "run/runyard-seats/held-back",
        "1000 memory: the online runners need 14.4 GiB and another job 4.1 GiB, more than the 16.4 GiB of the jobs' budget\n",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(
        out.contains("1 free seat(s) held back for ")
            && out.contains("queued jobs wait on GitHub: memory: the online runners need 14.4 GiB"),
        "{out}"
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[WARN   ] seats held"), "{out}");
    fs::remove_file(f.root().join("run/runyard-seats/held-back")).unwrap();
    // more seats than the limit: runyard-master went wrong
    for n in [2, 3] {
        f.write(
            &[
                "run/runyard-seats/seat.",
                &format!("runyard-runner@example.paper-2026.{n}.service"),
            ]
            .concat(),
            "12.000\n",
        );
    }
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[FAIL   ] seats held"), "{out}");
    assert!(out.contains("more seats than the limit"), "{out}");

    f.write(
        "etc/runyard/runyard.conf",
        "RUNYARD_ROOT=/srv/runyard\nRUNYARD_MAX_CONCURRENT_JOBS=two\n",
    );
    let (code, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[WARN   ] seats held"), "{out}");
    assert!(out.contains("must be auto or a number"), "{out}");
    let _ = code;
}

#[test]
fn an_interrupted_update_is_reported_loudly() {
    for (name, state_file, drained_file, state) in [
        (
            "left-new",
            "var/lib/runyard/maintenance/state",
            "var/lib/runyard/maintenance/drained",
            "draining since 2026-12-11 09:00:00Z\npid 4321\n",
        ),
        // written by the version that had the defect: in /run, without a pid
        (
            "left-old",
            "run/runyard/maintenance",
            "run/runyard/drained",
            "draining since 2026-12-11 09:00:00Z\n",
        ),
    ] {
        let f = Fake::new(name);
        f.host();
        f.tool(
            "systemctl",
            r#"case "$1" in
  show) printf 'ActiveState=inactive\nSubState=dead\n' ;;
  is-active) echo inactive ;;
esac"#,
        );
        // the update process (pid 4321) no longer exists
        f.write(state_file, state);
        f.write(drained_file, &format!("{PAPER_UNIT}\n"));
        let (code, out, err) = f.run(&["--root", &root_arg(&f), "status"]);
        assert_eq!(code, 1, "{out}{err}");
        assert!(out.contains("INTERRUPTED UPDATE"), "{out}");
        assert!(out.contains("STOPPED by an interrupted update"), "{out}");
        assert!(out.contains("sudo runyard start"), "{out}");
        let (_, out, _) = f.run(&["--root", &root_arg(&f), "status", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["maintenance_leftover"], true);
        let (code, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
        assert_eq!(code, 1);
        assert!(out.contains("[FAIL   ] maintenance"), "{out}");
        assert!(
            out.contains("ended without starting its runners again"),
            "{out}"
        );
        assert!(
            out.contains("runyard-runner@example.paper-2026.1.service"),
            "{out}"
        );
        // This host has no active recover timer (it came from an older version): nothing may
        // promise that the timer brings the runners back.
        assert!(!out.contains("recover.timer starts them"), "{out}");
        assert!(out.contains("nothing starts them automatically"), "{out}");
        let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
        assert!(!out.contains("recover.timer starts them"), "{out}");
        // With the timer active, it is named.
        f.tool(
            "systemctl",
            r#"case "$1" in
  show) printf 'ActiveState=inactive\nSubState=dead\n' ;;
  is-active) case "$2" in runyard-wreck.timer) echo active ;; *) echo inactive ;; esac ;;
esac"#,
        );
        let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
        assert!(out.contains("runyard-wreck.timer starts them"), "{out}");
    }
}

#[test]
fn doctor_finds_damaged_sign_in_files() {
    let f = Fake::new("creds");
    f.host();
    // cut short by a power cut or a full disk
    f.write(
        "srv/runyard/example.paper-2026.1/actions-runner/.credentials",
        "{\"scheme\":\"OAu",
    );
    let (code, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert_eq!(code, 1);
    assert!(
        out.contains("sign-in file .credentials is damaged"),
        "{out}"
    );
    assert!(
        out.contains("runyard add example/paper-2026 --reregister"),
        "{out}"
    );
    fs::remove_file(
        f.root()
            .join("srv/runyard/example.paper-2026.1/actions-runner/.credentials_rsaparams"),
    )
    .unwrap();
    f.write(
        "srv/runyard/example.paper-2026.1/actions-runner/.credentials",
        "{\"scheme\":\"OAuth\"}",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(
        out.contains("sign-in file .credentials_rsaparams is missing"),
        "{out}"
    );
}

#[test]
fn version_names_the_commit() {
    let f = Fake::new("version");
    let (code, out, _) = f.run(&["--version"]);
    assert_eq!(code, 0);
    let v = out.trim();
    let rest = v
        .strip_prefix(concat!("runyard ", env!("CARGO_PKG_VERSION")))
        .unwrap_or_else(|| panic!("{v}"));
    // a development build of a -DEV version carries its number since the last release:
    // 0.21.0-DEV.42 (build.rs); nothing else comes between the version and the commit
    let rest = match rest.strip_prefix('.') {
        Some(n) if env!("CARGO_PKG_VERSION").ends_with("-DEV") => {
            let (num, tail) = n.split_once(' ').unwrap_or_else(|| panic!("{v}"));
            assert!(num.parse::<u64>().is_ok(), "{v}");
            format!(" {tail}")
        }
        _ => rest.to_string(),
    };
    assert!(rest.starts_with(" ("), "{v}");
    assert!(v.ends_with(')'), "{v}");
}

#[test]
fn doctor_flags_a_runner_registered_to_a_public_repository() {
    let f = Fake::new("public-repo");
    f.host();
    // Without credentials GitHub answers 200 for a public repository and 404 for a private one.
    f.tool(
        "curl",
        r#"case "$*" in
  *-sSI*) printf 'HTTP/2 200\r\ndate: %s\r\n\r\n' "$(date -u '+%a, %d %b %Y %H:%M:%S GMT')" ;;
  *api.github.com/repos/*) printf 200 ;;
  *) printf 200 ;;
esac"#,
    );
    let (code, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(
        out.lines()
            .any(|l| l.starts_with("[FAIL   ] runner example/paper-2026 #1 ")
                && l.contains("is public")
                && l.contains("runyard remove example.paper-2026.1")),
        "{out}"
    );
    assert_ne!(code, 0);
    f.tool(
        "curl",
        r#"case "$*" in
  *-sSI*) printf 'HTTP/2 200\r\ndate: %s\r\n\r\n' "$(date -u '+%a, %d %b %Y %H:%M:%S GMT')" ;;
  *api.github.com/repos/*) printf 404 ;;
  *) printf 200 ;;
esac"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(
        out.lines()
            .any(|l| l.starts_with("[OK     ] runner example/paper-2026 #1 ")
                && l.contains("is not public")),
        "{out}"
    );
    // GitHub's limit without credentials used up: named as such, and api.github.com counts as
    // reached
    f.tool(
        "curl",
        r#"case "$*" in
  *-sSI*) printf 'HTTP/2 200\r\ndate: %s\r\n\r\n' "$(date -u '+%a, %d %b %Y %H:%M:%S GMT')" ;;
  *) printf '403 0' ;;
esac"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain"]);
    assert!(
        out.lines()
            .any(|l| l.contains("runner example/paper-2026 #1 ")
                && l.contains("could not check whether")
                && l.contains("60 an hour")),
        "{out}"
    );
    assert!(
        out.lines()
            .any(|l| l.starts_with("[OK     ] network https") && l.contains("HTTP 403")),
        "{out}"
    );
}

#[test]
fn a_unit_name_planted_in_the_runner_directory_is_not_trusted() {
    let f = Fake::new("planted-unit");
    f.host();
    f.tool(
        "systemctl",
        r#"echo "systemctl $*" >> "$FAKE_DIR/calls.log"
case "$1" in
  show) printf 'ActiveState=active\nSubState=running\n' ;;
  is-active) echo active ;;
esac"#,
    );
    let rd = "srv/runyard/example.paper-2026.1/actions-runner";
    // A job rewrote .service: an absolute path to a unit file it controls (systemctl enable
    // would link it in and --now would start it as root).
    f.write(
        &format!("{rd}/.service"),
        "/srv/runyard/example.paper-2026.1/evil.service\n",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(!out.contains("evil"), "{out}");
    // A valid name of another runner: only the root-owned record counts.
    f.write(
        &format!("{rd}/.service"),
        "runyard-runner@o.other.1.service\n",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status", "--json"]);
    assert!(!out.contains("o.other"), "{out}");
    assert!(out.contains(PAPER_UNIT), "{out}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap_or_default();
    assert!(!calls.contains("evil"), "{calls}");
    assert!(!calls.contains("o.other"), "{calls}");
}

#[test]
fn a_reused_pid_does_not_make_a_dead_update_look_alive() {
    let f = Fake::new("pid-reuse");
    f.host();
    // pid 4321 exists and its command line mentions bootstrap.sh, but it started at another time
    // than the update that wrote the state: the PID was reused.
    f.write(
        "var/lib/runyard/maintenance/state",
        "draining since 2026-12-11 09:00:00Z\npid 4321 1000\n",
    );
    f.write(
        "var/lib/runyard/maintenance/drained",
        &format!("{PAPER_UNIT}\n"),
    );
    f.write("proc/4321/cmdline", "bash\0ci/bootstrap.sh\0");
    f.write(
        "proc/4321/stat",
        "4321 (bash) S 1 4321 4321 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 999999 0 0\n",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(out.contains("INTERRUPTED UPDATE"), "{out}");
    // the same process that wrote the state: still running
    f.write(
        "proc/4321/stat",
        "4321 (bash) S 1 4321 4321 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 1000 0 0\n",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(!out.contains("INTERRUPTED UPDATE"), "{out}");
}

#[test]
fn a_job_cut_off_by_a_restart_is_not_shown_as_busy() {
    let f = Fake::new("cut-off");
    f.host();
    // the journal's last job never finished, the service runs again, and no job process exists
    f.tool("pgrep", "exit 1");
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(
        !out.contains(" busy ") && !out.contains("running jobs:"),
        "counted or listed as running: {out}"
    );
    assert!(out.contains("the last job was cut off: test (2)"), "{out}");
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status", "--verbose"]);
    assert!(!out.contains("busy: test (2)"), "{out}");
}

#[test]
fn config_set_changes_the_limit_atomically_and_status_shows_it() {
    use std::os::unix::fs::MetadataExt;
    let f = Fake::new("config");
    f.host();
    let conf = f.root().join("etc/runyard/runyard.conf");
    fs::write(
        &conf,
        "# shared settings\nRUNYARD_ROOT=/srv/runyard\nRUNYARD_MIN_FREE_GIB=1\nRUNYARD_MAX_CONCURRENT_JOBS=2\n",
    )
    .unwrap();
    fs::set_permissions(&conf, fs::Permissions::from_mode(0o640)).unwrap();
    let before = fs::metadata(&conf).unwrap();
    let r = root_arg(&f);
    let (code, out, err) = f.run(&["--root", &r, "config", "set", "max-concurrent-jobs", "3"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("max-concurrent-jobs 2 -> 3"), "{out}");
    assert!(
        out.contains("idle runners go offline first and runners with a job keep it"),
        "{out}"
    );
    let text = fs::read_to_string(&conf).unwrap();
    assert_eq!(
        text,
        "# shared settings\nRUNYARD_ROOT=/srv/runyard\nRUNYARD_MIN_FREE_GIB=1\nRUNYARD_MAX_CONCURRENT_JOBS=3\n"
    );
    let after = fs::metadata(&conf).unwrap();
    assert_eq!(after.mode() & 0o7777, 0o640);
    assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
    // no temporary file is left beside it
    let left: Vec<_> = fs::read_dir(conf.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(left.is_empty());
    let (_, out, _) = f.run(&["--root", &r, "config", "get", "max-concurrent-jobs"]);
    assert_eq!(out.trim(), "3");
    let (_, out, _) = f.run(&["--root", &r, "status"]);
    assert!(
        out.contains("seats held: 0 of 3 (max-concurrent-jobs)"),
        "{out}"
    );
    let (_, out, _) = f.run(&["--root", &r, "doctor", "--plain", "--offline"]);
    assert!(
        out.lines()
            .any(|l| l.contains("] seats held ") && l.contains(" 0 of 3 (max-concurrent-jobs)")),
        "{out}"
    );
    let (_, out, _) = f.run(&["--root", &r, "config", "list"]);
    // the names are in one column, as wide as the longest (0.23: 26)
    assert!(
        out.lines()
            .any(|l| l.starts_with("max-concurrent-jobs        3 ")),
        "{out}"
    );
    // what auto comes to on this host is said beside it (0.23): an eighth of its 19 GiB
    assert!(
        out.lines()
            .any(|l| l.starts_with("memory-reserve ") && l.contains(" auto (2.4G) ")),
        "{out}"
    );
    assert!(
        out.lines().any(|l| l.starts_with("memory-per-job ")
            && l.contains(" auto ")
            && l.contains("(default)")),
        "{out}"
    );
    assert!(!out.contains("slot-wait-seconds"), "{out}");
    let (code, _, err) = f.run(&["--root", &r, "config", "set", "pause-when-full", "off"]);
    assert_ne!(code, 0);
    assert!(err.contains("pause-when-full is retired in 0.19"), "{err}");
    // invalid keys and values change nothing
    for bad in [
        vec!["config", "set", "max-concurrent-jobs", "17"],
        vec!["config", "set", "max-concurrent-jobs", "3; reboot"],
        vec!["config", "set", "runner-root", "/tmp"],
    ] {
        let mut a = vec!["--root", r.as_str()];
        a.extend(bad.iter().copied());
        let (code, _, _) = f.run(&a);
        assert_ne!(code, 0);
        assert_eq!(fs::read_to_string(&conf).unwrap(), text);
    }
}

#[test]
fn config_set_over_ssh_checks_first() {
    let f = Fake::new("config-remote");
    f.tool("ssh", r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"; exit 0"#);
    let (code, _, _) = f.run(&[
        "--host",
        "host-a",
        "config",
        "set",
        "max-concurrent-jobs",
        "3",
    ]);
    assert_eq!(code, 0);
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        calls.contains("sudo runyard config set max-concurrent-jobs 3"),
        "{calls}"
    );
    let (code, _, err) = f.run(&[
        "--host",
        "host-a",
        "config",
        "set",
        "max-concurrent-jobs",
        "x",
    ]);
    assert_ne!(code, 0);
    assert!(err.contains("whole number"), "{err}");
    assert_eq!(fs::read_to_string(f.dir.join("calls.log")).unwrap(), calls);
}

#[test]
fn a_runner_waiting_for_a_seat_is_shown_and_not_a_failure() {
    let f = Fake::new("seat");
    f.host();
    let unit = PAPER_UNIT;
    f.write(&format!("run/runyard-seats/wait.{unit}"), "12.5\n");
    f.tool(
        "systemctl",
        r#"case "$1" in
  show) if [ "$2" = runyard-master.service ]; then printf 'ActiveState=active\nSubState=running\n'; else printf 'ActiveState=inactive\nSubState=dead\n'; fi ;;
  is-active) if [ "$2" = -q ]; then [ "$3" = runyard-master.service ]; exit; fi; if [ "$2" = runyard-master.service ]; then echo active; exit 0; fi; echo inactive; exit 3 ;;
esac"#,
    );
    f.tool("pgrep", "exit 1");
    let (code, out, err) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(out.contains("0 active, 1 on standby"), "{out}{err}");
    assert_eq!(code, 0, "{out}");
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status", "--verbose"]);
    assert!(out.contains("on standby"), "{out}");
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(
        out.lines()
            .any(|l| l.starts_with("[OK     ] runner example/paper-2026 #1")
                && l.contains("offline on purpose, waiting for one of this host's seats")),
        "{out}"
    );
    assert!(
        out.lines().any(|l| l.starts_with("[OK     ] seats")
            && l.contains("an idle runner gives its seat up after 30 s")),
        "{out}"
    );
    // runyard-master's look at queued jobs is shown; a token GitHub refuses is a warning
    let demand = f.root().join("run/runyard-scout/out/demand.json");
    fs::create_dir_all(demand.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fs::write(
        &demand,
        format!(
            r#"{{"at": {now}, "groups": {{"runyard-runner@example.paper-2026": {{"queued": 2, "oldest": 40}}}}, "repos": {{"runyard-runner@example.paper-2026": "example/paper-2026"}}}}"#
        ),
    )
    .unwrap();
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(
        out.contains("seats: to the repositories whose jobs are queued")
            && out.contains("example/paper-2026 2 queued (oldest 40 s)"),
        "{out}"
    );
    fs::write(
        &demand,
        format!(r#"{{"at": {now}, "groups": {{}}, "fallback": "GitHub rejected the read token for example"}}"#),
    )
    .unwrap();
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(
        out.lines()
            .any(|l| l.starts_with("[WARN   ] seats") && l.contains("rejected the read token")),
        "{out}"
    );
    fs::write(
        &demand,
        format!(r#"{{"at": {now}, "groups": {{}}, "fallback": "no read token for example (add one with: runyard token set example --host <host>)"}}"#),
    )
    .unwrap();
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(
        out.lines()
            .any(|l| l.starts_with("[OK     ] seats") && l.contains("no read token")),
        "{out}"
    );
    fs::remove_file(&demand).unwrap();
    // a unit that is stopped without being on standby is not mistaken for one
    fs::remove_file(f.root().join(format!("run/runyard-seats/wait.{unit}"))).unwrap();
    let (code, out, _) = f.run(&["--root", &root_arg(&f), "status"]);
    assert!(!out.contains("waiting for a seat"), "{out}");
    assert_eq!(code, 1, "{out}");
    // without runyard-master, runners still wait, but do not take turns: a warning
    f.write(&format!("run/runyard-seats/wait.{unit}"), "12.5\n");
    f.tool(
        "systemctl",
        r#"case "$1" in
  show) printf 'ActiveState=inactive\nSubState=dead\n' ;;
  is-active) if [ "$2" = -q ]; then exit 1; fi; echo inactive; exit 3 ;;
esac"#,
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(
        out.lines()
            .any(|l| l.starts_with("[WARN   ] seats") && l.contains("do not take turns")),
        "{out}"
    );
}

/// ssh and gh for `sync`: the host's state comes from $FAKE_DIR/state, uploads are kept, and
/// every call is logged.
fn fake_sync(f: &Fake, state: &str) {
    fs::write(f.dir.join("state"), state).unwrap();
    f.tool("ssh-add", "exit 0");
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *RUNYARD-VERSION*) cat "$FAKE_DIR/state" ;;
  *" runyard --version") cat "$FAKE_DIR/after" 2>/dev/null || exit 1 ;;
  *mktemp*) n=$(ls "$FAKE_DIR" | grep -c '^up-'); cat > "$FAKE_DIR/up-$n"; printf /dev/shm/runyard-token.UP$n ;;
  *RUNYARD-FETCH*|*"set -eu"*) echo "RUNYARD-FETCH already at abc"; echo "RUNYARD-STATE a b" ;;
  *"cat > "*) cat > /dev/null ;;
esac
exit 0"#,
    );
    f.tool(
        "gh",
        &format!(
            r#"echo "gh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *--jq\ .visibility*) echo private ;;
  "variable get"*) echo "variable CI_RUNS_ON was not found" >&2; exit 1 ;;
  "variable set"*|"variable delete"*) exit 0 ;;
  *registration-token*|*remove-token*) echo {TOKEN} ;;
  *) exit 1 ;;
esac"#
        ),
    );
    f.write(
        "runyard.toml",
        r#"
[hosts.host-a]
config = { max-concurrent-jobs = 3 }
serve = ["acme/BetaRun-dev"]
"#,
    );
}

/// The host state of the sync tests, with the host on this build's version.
fn sync_state() -> String {
    SYNC_STATE.replace(
        "runyard 0.8.0",
        &format!("runyard {}", env!("CARGO_PKG_VERSION")),
    )
}

const SYNC_STATE: &str = "RUNYARD-VERSION runyard 0.8.0 (abcdef1)
RUNYARD-RECORD acme.BetaRun-dev.1
{\"instance\": \"acme.BetaRun-dev.1\", \"url\": \"https://github.com/acme/BetaRun-dev\"}
RUNYARD-RECORD old-1
{\"instance\": \"old-1\", \"url\": \"https://github.com/acme/Gone\"}
RUNYARD-CONF
RUNYARD_MAX_CONCURRENT_JOBS=2
";

#[test]
fn a_locally_built_runyard_shows_its_plan_and_changes_no_host() {
    let f = Fake::new("sync-local-build");
    fake_sync(&f, &sync_state());
    let file = f.root().join("runyard.toml");
    let path = format!(
        "{}:{}",
        f.dir.join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let run = |extra: &[&str]| {
        let mut args = vec!["sync", "--file", file.to_str().unwrap(), "--yes"];
        args.extend_from_slice(extra);
        let o = Command::new(env!("CARGO_BIN_EXE_runyard"))
            .args(&args)
            .env("PATH", &path)
            .env("FAKE_DIR", &f.dir)
            .env("HOME", f.dir.join("home"))
            .env("RUNYARD_TESTING", "1")
            .env("RUNYARD_TEST_LOCAL_GATE", "1")
            .env("LC_ALL", "C")
            .env(
                "RUNYARD_DOWNLOAD_BASE",
                format!("file://{}", f.dir.join("rel").display()),
            )
            .env_remove("RUNYARD_DIR")
            .env_remove("RUNYARD_FILE")
            .env_remove("RUNYARD_FLEET")
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).to_string(),
        )
    };
    let (code, out) = run(&[]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("built locally (not a published build)"),
        "{out}"
    );
    assert!(
        out.contains("nothing was changed: this runyard was built locally"),
        "{out}"
    );
    assert!(
        !out.contains("config  max-concurrent-jobs: 2 -> 3\n  ✓"),
        "{out}"
    );
    // asked for in so many words, it goes on past that stop
    let (_, out) = run(&["--allow-local-build"]);
    assert!(
        !out.contains("this runyard was built locally, not published"),
        "{out}"
    );
}

#[test]
fn sync_without_apply_only_shows_the_plan() {
    let f = Fake::new("sync-plan");
    fake_sync(&f, &sync_state());
    let file = f.root().join("runyard.toml");
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap()]);
    // not as declared, and no terminal to ask: the plan, and a last line that says what to do
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        out.trim_end().ends_with(
            "✗ 5 changes planned; nothing was changed (no terminal to ask). Next: runyard sync --yes"
        ),
        "{out}"
    );
    for want in [
        "config  max-concurrent-jobs: 2 -> 3",
        "add     acme/BetaRun-dev: 3 runner(s) #1..3 (has #1)",
        "remove  old-1 (acme/Gone, not declared for this host",
        "delete  acme/Gone: CI_RUNS_ON",
        "set     acme/BetaRun-dev: CI_RUNS_ON=",
        "nothing was changed",
        // what differs from the defaults, in one line; the version as a person reads it
        "  settings: max-concurrent-jobs=3\n",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }
    assert!(
        out.contains(&format!(
            "host-a  {} (abcdef1)\n",
            env!("CARGO_PKG_VERSION")
        )),
        "{out}"
    );
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(!calls.contains("sudo"), "{calls}");
    assert!(
        !calls.contains("variable set") && !calls.contains("variable delete"),
        "{calls}"
    );
    assert!(
        !calls.contains("token"),
        "no token is asked for by a plan: {calls}"
    );
}

#[test]
fn sync_plans_the_latest_release_for_a_host_and_names_a_missing_answer() {
    let f = Fake::new("sync-version");
    fake_sync(&f, &sync_state());
    let file = f.root().join("runyard.toml");
    // no answer about the latest release: said, and runyard is left as it is
    let (_, out, _) = f.run_dev(&["sync", "--file", file.to_str().unwrap()]);
    assert!(
        out.contains("host-a: cannot") && out.contains("its runyard is left as it is"),
        "{out}"
    );
    assert!(!out.contains("  update  "), "{out}");
    fs::create_dir_all(f.dir.join("rel")).unwrap();
    fs::write(f.dir.join("rel/latest"), "v99.0.0\n").unwrap();
    let (_, out, _) = f.run_dev(&["sync", "--file", file.to_str().unwrap()]);
    assert!(
        out.contains(&format!(
            "  update  {} (abcdef1) -> 99.0.0 (after the running jobs)",
            env!("CARGO_PKG_VERSION")
        )),
        "{out}"
    );
}

#[test]
fn sync_apply_starts_one_job_per_host_with_tokens_in_files() {
    let f = Fake::new("sync-apply");
    fake_sync(&f, &sync_state());
    let file = f.root().join("runyard.toml");
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{out}{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        !calls.contains(TOKEN),
        "token leaked into a command line:\n{calls}"
    );
    // CI_RUNS_ON of the dropped repository goes before its runners
    let del = calls
        .find("gh variable delete CI_RUNS_ON --repo acme/Gone")
        .expect(&calls);
    let start = calls.find("sudo runyard host sync-start").expect(&calls);
    assert!(del < start, "{calls}");
    assert!(
        calls.contains("gh variable set CI_RUNS_ON --repo acme/BetaRun-dev"),
        "{calls}"
    );
    assert!(
        calls.contains("ssh -t -o LogLevel=ERROR -- host-a runyard host sync-follow"),
        "{calls}"
    );
    // (the state script asks `sync-start --help` what the host can do)
    assert_eq!(
        calls.matches("sudo runyard host sync-start").count(),
        1,
        "{calls}"
    );
    // the job: the last upload
    let ups: Vec<String> = (0..10)
        .map(|n| f.dir.join(format!("up-{n}")))
        .filter(|p| p.exists())
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    let job: serde_json::Value = serde_json::from_str(ups.last().unwrap()).unwrap();
    let steps: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["do"].as_str().unwrap())
        .collect();
    assert_eq!(steps, ["config", "add", "remove"], "{job}");
    assert_eq!(job["steps"][1]["count"], 3);
    assert!(
        job["steps"][1]["token"]
            .as_str()
            .unwrap()
            .starts_with("/dev/shm/runyard-token.")
    );
    assert!(ups[..ups.len() - 1].iter().all(|u| u.trim() == TOKEN));
    assert!(!ups.last().unwrap().contains(TOKEN));
}

#[test]
fn sync_refuses_an_old_host_and_a_public_repository() {
    let f = Fake::new("sync-refuse");
    fake_sync(&f, &SYNC_STATE.replace("runyard 0.8.0", "runyard 0.7.2"));
    let file = f.root().join("runyard.toml");
    let (code, out, _) = f.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 1);
    assert!(
        out.contains("Install it again first: runyard init --host host-a"),
        "{out}"
    );
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        !calls.contains("sudo")
            && !calls.contains("variable set")
            && !calls.contains("variable delete"),
        "{calls}"
    );

    let g = Fake::new("sync-public");
    fake_sync(&g, &sync_state());
    g.tool(
        "gh",
        r#"echo "gh $*" >> "$FAKE_DIR/calls.log"; echo public"#,
    );
    let file = g.root().join("runyard.toml");
    let (code, out, _) = g.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 1);
    assert!(out.contains("acme/BetaRun-dev is public"), "{out}");
    let calls = fs::read_to_string(g.dir.join("calls.log")).unwrap();
    assert!(!calls.contains("ssh"), "{calls}");
}

/// The commit of this checkout, whose development build `published_dev` lays out.
fn head() -> String {
    let o = Command::new("git")
        .args(["-C", env!("CARGO_MANIFEST_DIR"), "rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn a_host_left_on_its_old_build_is_not_as_declared() {
    let old = oldest_taken_over();
    // the install ended without switching (a job ran past the wait, a step failed, it was
    // stopped): whatever the host said, its version says it
    let f = Fake::new("sync-not-switched");
    fake_sync(
        &f,
        &SYNC_STATE
            .replace("runyard 0.8.0", &format!("runyard {old}-DEV.80"))
            .replace("RUNYARD-CONF", "RUNYARD-INSTALL\nRUNYARD-CONF"),
    );
    f.published_dev();
    let c = head();
    fs::write(
        f.dir.join("after"),
        format!("runyard {old}-DEV.80 (abcdef1, dev build)\n"),
    )
    .unwrap();
    f.write(
        "runyard.toml",
        &format!(
            "[hosts.host-a]\nversion = \"dev@{c}\"\nconfig = {{ max-concurrent-jobs = 2 }}\nserve = [\"acme/BetaRun-dev\"]\n"
        ),
    );
    let file = f.root().join("runyard.toml");
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        out.contains(&format!(
            "host-a: still {old}-DEV.80 (abcdef1): dev build {} was not switched in",
            &c[..7]
        )),
        "{out}"
    );
    assert!(!out.contains("as declared ("), "{out}");
}

#[test]
fn sync_installs_the_pinned_build_with_host_install_under_the_same_sudo() {
    let old = oldest_taken_over();
    let f = Fake::new("sync-install");
    fake_sync(
        &f,
        &SYNC_STATE
            .replace("runyard 0.8.0", &format!("runyard {old}-DEV.80"))
            .replace("RUNYARD-CONF", "RUNYARD-INSTALL\nRUNYARD-CONF"),
    );
    f.published_dev();
    let c = head();
    // the host runs the build after the update
    fs::write(
        f.dir.join("after"),
        format!("runyard {old}-DEV.1 ({}, dev build)\n", &c[..7]),
    )
    .unwrap();
    f.write(
        "runyard.toml",
        &format!(
            "[hosts.host-a]\nversion = \"dev@{c}\"\nconfig = {{ max-concurrent-jobs = 2 }}\nserve = [\"acme/BetaRun-dev\"]\n"
        ),
    );
    let file = f.root().join("runyard.toml");
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.contains(&format!(
            "-> dev build {} (after the running jobs)",
            &c[..7]
        )),
        "{out}"
    );
    assert!(out.contains("config  channel: release -> off"), "{out}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        calls.contains("cat > \"$HOME/.runyard-incoming\"/SHA256SUMS"),
        "{calls}"
    );
    assert!(
        calls.contains(&format!(
            "sudo sh -c \"runyard host install dev@{c} --from '$HOME/.runyard-incoming' --detach || exit 90; runyard host sync-start "
        )),
        "{calls}"
    );
    assert_eq!(calls.matches("sudo").count(), 1, "one sudo: {calls}");
}

#[test]
fn a_hosts_install_and_sync_said_as_events_are_laid_out_here() {
    let old = oldest_taken_over();
    let f = Fake::new("sync-events");
    fake_sync(
        &f,
        &SYNC_STATE
            .replace("runyard 0.8.0", &format!("runyard {old}-DEV.24"))
            .replace(
                "RUNYARD-CONF",
                "RUNYARD-INSTALL\nRUNYARD-EVENTS\nRUNYARD-INSTALL-EVENTS\nRUNYARD-CONF",
            ),
    );
    // the host: a sudo prompt, the install's own lines and how it ended, then the sync's steps
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *RUNYARD-VERSION*) cat "$FAKE_DIR/state" ;;
  *" runyard --version") cat "$FAKE_DIR/after" 2>/dev/null || exit 1 ;;
  *mktemp*) n=$(ls "$FAKE_DIR" | grep -c '^up-'); cat > "$FAKE_DIR/up-$n"; printf /dev/shm/runyard-token.UP$n ;;
  *"cat > "*) cat > /dev/null ;;
  *"host install"*)
    printf '[sudo] password for hostadmin: '
    printf '\r\n{"event":"output","text":"install-cli: checked against SHA256SUMS"}\r\n'
    printf '{"event":"ok","text":"installed; it works here after the switch"}\r\n' ;;
  *"sync-follow --events"*)
    printf '{"event":"step","text":"[1/1] config set max-concurrent-jobs 2"}\r\n'
    printf '{"event":"output","text":"runyard: max-concurrent-jobs 3 -> 2"}\r\n'
    printf '{"event":"ok","text":"config set max-concurrent-jobs 2"}\r\n' ;;
esac
exit 0"#,
    );
    f.published_dev();
    let c = head();
    // the host runs the build after the update
    fs::write(
        f.dir.join("after"),
        format!("runyard {old}-DEV.1 ({}, dev build)\n", &c[..7]),
    )
    .unwrap();
    f.write(
        "runyard.toml",
        &format!(
            "[hosts.host-a]\nversion = \"dev@{c}\"\nconfig = {{ max-concurrent-jobs = 2 }}\nserve = [\"acme/BetaRun-dev\"]\n"
        ),
    );
    let file = f.root().join("runyard.toml");
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{out}{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert!(
        calls.contains("--detach --events || exit 90; runyard host sync-start "),
        "{calls}"
    );
    assert!(calls.contains("host sync-follow --events"), "{calls}");
    // the prompt as it came; each step one line; the programs' own lines kept back
    for want in [
        "[sudo] password for hostadmin: \n",
        "  ok installed; it works here after the switch\n",
        "  ok config set max-concurrent-jobs 2\n",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }
    for not in ["install-cli", "3 -> 2", "\"event\""] {
        assert!(!out.contains(not), "{not:?} in:\n{out}");
    }
}

#[test]
fn sync_offers_a_newer_runyard_for_this_machine_first() {
    let f = Fake::new("sync-newer-here");
    fake_sync(&f, &sync_state());
    // a newer development build than this one is published
    let other = "1".repeat(40);
    let tag = format!("dev-{}", &other[..12]);
    let d = f.dir.join("rel/download").join(&tag);
    fs::create_dir_all(&d).unwrap();
    fs::write(f.dir.join("rel/dev-latest"), format!("{tag}\n")).unwrap();
    fs::write(
        d.join("SHA256SUMS"),
        format!(
            "{}  runyard-dev-{other}-x86_64-unknown-linux-musl.tar.gz\n",
            "0".repeat(64)
        ),
    )
    .unwrap();
    let file = f.root().join("runyard.toml");
    // no terminal to ask: offered, kept, and the hosts planned with this one
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap()]);
    assert_eq!(code, 1, "{out}{err}");
    for want in [
        "this machine",
        "  update  ",
        "-> dev build 1111111 (then this sync goes on with it)",
        "this machine keeps its runyard; the hosts are planned with it",
        "host-a",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }
}

#[test]
fn sync_updates_a_host_before_host_install_the_way_it_was() {
    let old = oldest_taken_over();
    let f = Fake::new("sync-old-update");
    // a development build of 0.22: the oldest a sync takes over
    fake_sync(
        &f,
        &SYNC_STATE.replace(
            "runyard 0.8.0",
            &format!("runyard {old}-DEV.60 (abc1234, dev build)"),
        ),
    );
    f.published_dev();
    let c = head();
    // the host runs the build after the update
    fs::write(
        f.dir.join("after"),
        format!("runyard {old}-DEV.1 ({}, dev build)\n", &c[..7]),
    )
    .unwrap();
    f.write(
        "runyard.toml",
        &format!("[hosts.host-a]\nversion = \"dev@{c}\"\nserve = [\"acme/BetaRun-dev\"]\n"),
    );
    let file = f.root().join("runyard.toml");
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{out}{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    // the update, then the rest of the sync, under one sudo (doctor is not run between them)
    // (the flags between them follow the terminal: --utf8, --color)
    let update = calls.find("run-update.sh --prebuilt '$HOME/.runyard-incoming'");
    let start = calls.find(" || exit 90; runyard host sync-start ");
    assert!(
        matches!((update, start), (Some(u), Some(s)) if u < s && !calls[u..s].contains('\n')),
        "{calls}"
    );
    // one sudo that may ask for the password (the checkout's `sudo -n` never asks)
    assert_eq!(
        calls.matches("sudo").count() - calls.matches("sudo -n").count(),
        1,
        "one sudo: {calls}"
    );
    assert!(!calls.contains("runyard doctor"), "{calls}");
    assert!(!calls.contains("host install dev@"), "{calls}");
}

#[test]
fn the_hosts_are_updated_by_sync_alone_and_the_old_ways_say_so() {
    let f = Fake::new("hosts-by-sync");
    fake_sync(&f, &sync_state());
    let file = f.root().join("runyard.toml");
    for args in [
        vec!["update", "--host", "host-a"],
        vec!["update", "--all"],
        vec!["update", "--host", "host-a", "--follow"],
        vec!["sync", "--file", file.to_str().unwrap(), "--now"],
    ] {
        let (code, out, err) = f.run_dev(&args);
        assert_ne!(code, 0, "{args:?}: {out}{err}");
        assert!(
            err.contains("runyard update installs runyard on this machine only")
                && err.contains("runyard sync installs it"),
            "{args:?}: {err}"
        );
    }
    assert!(!f.dir.join("calls.log").exists(), "nothing was reached");
}

/// The sync options renamed or removed in 0.22 say what to type instead, and change nothing.
#[test]
fn sync_follow_and_apply_say_what_to_type_now() {
    let f = Fake::new("sync-renamed");
    fake_sync(&f, &sync_state());
    let file = f.root().join("runyard.toml");
    let file = file.to_str().unwrap();
    let (code, _, err) = f.run_dev(&["sync", "--file", file, "--follow"]);
    assert_ne!(code, 0);
    assert!(err.contains("sync --watch"), "{err}");
    let (code, _, err) = f.run_dev(&["sync", "--file", file, "--apply"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("--apply was removed") && err.contains("--yes"),
        "{err}"
    );
    assert!(!f.dir.join("calls.log").exists(), "nothing was reached");
}

/// The declaration by its name before 0.22 (fleet.toml) is still read, with a note to rename it.
#[test]
fn the_declaration_by_its_old_name_is_read_with_a_note() {
    let f = Fake::new("old-name");
    let dir = f.dir.join("home/.config/runyard");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("fleet.toml"), "not toml [\n").unwrap();
    let (code, _, err) = f.run_dev(&["sync", "--no-fetch"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("rename it: git mv fleet.toml runyard.toml"),
        "{err}"
    );
    fs::write(dir.join("runyard.toml"), "not toml either [\n").unwrap();
    let (_, _, err) = f.run_dev(&["sync", "--no-fetch"]);
    assert!(
        !err.contains("is now runyard.toml") && err.contains("runyard.toml"),
        "{err}"
    );
}

/// A misspelt or invalid line in the settings file is a failure that names it, not silently ignored.
#[test]
fn doctor_refuses_unknown_and_invalid_settings() {
    let f = Fake::new("settings");
    f.host();
    fs::write(
        f.root().join("etc/runyard/runyard.conf"),
        "RUNYARD_ROOT=/srv/runyard\nRUNYARD_MAX_CONCURENT_JOBS=3\nRUNYARD_MIN_FREE_GIB=0\n",
    )
    .unwrap();
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    let line = out
        .lines()
        .find(|l| l.starts_with("[FAIL   ] settings"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        line.contains("unknown setting RUNYARD_MAX_CONCURENT_JOBS (misspelt? it is ignored)"),
        "{line}"
    );
    assert!(
        line.contains(
            "RUNYARD_MIN_FREE_GIB: min-free-gib must be auto or between 1 and 10000, not 0"
        ),
        "{line}"
    );
    fs::write(
        f.root().join("etc/runyard/runyard.conf"),
        "RUNYARD_ROOT=/srv/runyard\nRUNYARD_MAX_CONCURRENT_JOBS=3\n",
    )
    .unwrap();
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(out.contains("[OK     ] settings"), "{out}");
    // a setting retired in 0.19 warns, and is ignored
    fs::write(
        f.root().join("etc/runyard/runyard.conf"),
        "RUNYARD_ROOT=/srv/runyard\nRUNYARD_MAX_CONCURRENT_JOBS=3\nRUNYARD_SLOT_WAIT_SECONDS=60\n",
    )
    .unwrap();
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    let line = out
        .lines()
        .find(|l| l.starts_with("[WARN   ] settings"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        line.contains("RUNYARD_SLOT_WAIT_SECONDS (slot-wait-seconds is retired in 0.19"),
        "{line}"
    );
}

/// On a host the program also runs as runyard-master, runyard-wreck and runyard-clerk (links in
/// each release): the name stands for the arguments of its role.
#[test]
fn the_role_names_run_their_subcommands() {
    let t = testkit::TempDir::new("roles");
    for (name, want) in [
        ("runyard-master", "Usage: runyard host master"),
        ("runyard-wreck", "Usage: runyard host wreck"),
        ("runyard-clerk", "Usage: runyard hook"),
    ] {
        let l = t.path().join(name);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_runyard"), &l)
            .unwrap_or_else(|e| panic!("{e}"));
        let o = std::process::Command::new(&l)
            .arg("--help")
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains(want), "{name} --help: {out}");
    }
}

/// sync tells what a host's runyard can do by the options its --help shows (STATE_SCRIPT in
/// src/cli/sync.rs): each option it looks for must be shown, not hidden.
#[test]
fn the_options_sync_looks_for_are_in_the_help() {
    for (args, flag) in [
        (&["add", "--help"][..], "--reregister-member"),
        (&["host", "sync-start", "--help"][..], "--install"),
        (&["host", "sync-follow", "--help"][..], "--events"),
        (&["host", "install", "--help"][..], "--events"),
    ] {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_runyard"))
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains(flag), "runyard {}: {out}", args.join(" "));
    }
}

/// git in `dir`, with an author of its own and nothing from the user's configuration.
fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// A configuration repository: origin (bare), the checkout sync reads, and a second checkout
/// that stands for another machine.
fn config_repo(f: &Fake) -> (PathBuf, PathBuf) {
    let origin = f.dir.join("origin.git");
    let mine = f.dir.join("mine");
    let other = f.dir.join("other");
    git_in(
        &f.dir,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git_in(
        &f.dir,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            mine.to_str().unwrap(),
        ],
    );
    fs::copy(f.root().join("runyard.toml"), mine.join("runyard.toml")).unwrap();
    git_in(&mine, &["add", "runyard.toml"]);
    git_in(&mine, &["commit", "-q", "-m", "declaration"]);
    git_in(&mine, &["push", "-q", "-u", "origin", "main"]);
    git_in(
        &f.dir,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    (mine, other)
}

fn change_and_push(other: &std::path::Path, branch: &str) {
    let text = fs::read_to_string(other.join("runyard.toml")).unwrap();
    fs::write(other.join("runyard.toml"), format!("{text}\n# changed\n")).unwrap();
    git_in(other, &["commit", "-q", "-am", "change"]);
    git_in(other, &["push", "-q", "origin", &format!("HEAD:{branch}")]);
}

#[test]
fn sync_fetches_the_configuration_and_stops_when_the_checkout_is_not_what_origin_has() {
    let f = Fake::new("sync-confrepo");
    fake_sync(&f, &sync_state());
    let (mine, other) = config_repo(&f);
    let file = mine.join("runyard.toml");
    let sync = || f.run_dev(&["sync", "--file", file.to_str().unwrap()]);

    // up to date: the plan is shown (not applied: no terminal to ask)
    let (code, out, err) = sync();
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        out.contains("nothing was changed (no terminal to ask)"),
        "{out}"
    );
    assert!(out.contains("add     acme/BetaRun-dev"), "{out}");

    // another machine pushed a change to the default branch: fetched and brought forward here
    // (this checkout has nothing of its own), then the plan of what was pushed
    change_and_push(&other, "main");
    let (code, out, _) = sync();
    assert!(
        code == 1
            && out.contains("pulled 1 commit of origin/main: ")
            && out.contains("add     acme/BetaRun-dev")
            && out.contains("changes planned"),
        "{out}"
    );
    assert!(
        fs::read_to_string(&file).unwrap().contains("# changed"),
        "the checkout was brought forward"
    );

    // behind, but with a change of its own: nothing is pulled over it, and sync stops
    change_and_push(&other, "main");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, format!("{text}\n# mine\n")).unwrap();
    let (code, out, _) = sync();
    assert_eq!(code, 1, "{out}");
    assert!(
        !out.contains("pulled")
            && out.contains("1 commit(s) behind origin/main")
            && out.contains("not committed (runyard.toml)")
            && out.contains("✗ nothing was changed: the declaration's checkout is not what was pushed. Next: fix it as said above, then runyard sync"),
        "{out}"
    );
    assert!(
        !out.contains("add     acme/BetaRun-dev"),
        "no plan from an old declaration: {out}"
    );
    fs::write(&file, &text).unwrap();
    git_in(&mine, &["pull", "-q", "--ff-only"]);
    // up to date again: the plan, not a stop (1: changes planned, no terminal to ask)
    let (code, out, _) = sync();
    assert!(
        code == 1 && out.contains("add     acme/BetaRun-dev") && out.contains("changes planned"),
        "{out}"
    );

    // a change to the declaration on another branch only
    change_and_push(&other, "config");
    let (code, out, _) = sync();
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains(
            "origin/config has 1 commit(s) that change the declaration and are not on origin/main"
        ),
        "{out}"
    );
    git_in(&mine, &["merge", "-q", "--ff-only", "origin/config"]);
    git_in(&mine, &["push", "-q", "origin", "main"]);
    // up to date again: the plan, not a stop (1: changes planned, no terminal to ask)
    let (code, out, _) = sync();
    assert!(
        code == 1 && out.contains("add     acme/BetaRun-dev") && out.contains("changes planned"),
        "{out}"
    );

    // the checkout follows another branch
    git_in(
        &mine,
        &["switch", "-q", "-c", "config", "--track", "origin/config"],
    );
    let (code, out, _) = sync();
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("on config, which follows origin/config"),
        "{out}"
    );
    git_in(&mine, &["switch", "-q", "main"]);

    // changes that are not committed
    fs::write(&file, fs::read_to_string(&file).unwrap() + "\n").unwrap();
    let (code, out, _) = sync();
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("not committed (runyard.toml)"), "{out}");

    // sync changed nothing in the checkout: no pull, merge, commit or push of its own
    assert!(git_in(&mine, &["status", "--porcelain"]).contains("runyard.toml"));
    assert_eq!(
        git_in(&mine, &["rev-parse", "HEAD"]),
        git_in(&mine, &["rev-parse", "origin/main"])
    );
}

#[test]
fn add_allow_public_is_refused_and_says_why() {
    let f = Fake::new("allow-public");
    for args in [
        vec!["add", "acme/open", "--allow-public"],
        vec!["add", "acme/open", "--allow-public", "--host", "host-a"],
    ] {
        let (code, out, err) = f.run(&args);
        assert_ne!(code, 0, "{args:?}: {out}{err}");
        assert!(
            err.contains("--allow-public was removed in 0.21"),
            "{args:?}: {err}"
        );
    }
    assert!(!f.dir.join("calls.log").exists(), "nothing was reached");
}

/// doctor fails a runner whose .env holds more than registration wrote (seat-check then keeps it
/// offline), and says how to set it right.
#[test]
fn doctor_fails_a_runner_whose_env_was_changed() {
    let f = Fake::new("env-changed");
    f.host();
    f.write(
        "srv/runyard/example.paper-2026.1/actions-runner/.env",
        "ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh\nACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh\nLD_PRELOAD=/tmp/x.so\n",
    );
    let (_, out, _) = f.run(&["--root", &root_arg(&f), "doctor", "--plain", "--offline"]);
    assert!(
        out.contains("actions-runner/.env: its .env sets LD_PRELOAD")
            && out.contains("sudo runyard remove example.paper-2026.1 --purge, then runyard sync"),
        "{out}"
    );
}

/// Hosts whose sync installs runyard itself are all started before any is followed: each start
/// returns at once, so every sudo password is asked at the beginning, not after the hosts before
/// have drained.
#[test]
fn hosts_that_install_in_their_sync_are_all_started_before_one_is_followed() {
    let old = oldest_taken_over();
    let f = Fake::new("sync-install-first");
    fake_sync(
        &f,
        &SYNC_STATE
            .replace("runyard 0.8.0", &format!("runyard {old}-DEV.24"))
            .replace(
                "RUNYARD-CONF",
                "RUNYARD-INSTALL\nRUNYARD-EVENTS\nRUNYARD-INSTALL-EVENTS\nRUNYARD-SYNC-INSTALL\nRUNYARD-CONF",
            ),
    );
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in
  *RUNYARD-VERSION*) cat "$FAKE_DIR/state" ;;
  *" runyard --version") cat "$FAKE_DIR/after" 2>/dev/null || exit 1 ;;
  *mktemp*) n=$(ls "$FAKE_DIR" | grep -c '^up-'); cat > "$FAKE_DIR/up-$n"; printf /dev/shm/runyard-token.UP$n ;;
  *"cat > "*) cat > /dev/null ;;
  *"sync-follow --events"*)
    printf '{"event":"step","text":"install runyard"}\r\n'
    printf '{"event":"ok","text":"install runyard"}\r\n' ;;
esac
exit 0"#,
    );
    f.published_dev();
    let c = head();
    fs::write(
        f.dir.join("after"),
        format!("runyard {old}-DEV.1 ({}, dev build)\n", &c[..7]),
    )
    .unwrap();
    f.write(
        "runyard.toml",
        &format!(
            "[defaults]\nversion = \"dev@{c}\"\nserve = [\"acme/BetaRun-dev\"]\n\n[hosts.host-a]\n\n[hosts.host-b]\n"
        ),
    );
    let file = f.root().join("runyard.toml");
    let (code, out, err) = f.run_dev(&["sync", "--file", file.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{out}{err}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    let starts: Vec<usize> = calls
        .match_indices("sudo runyard host sync-start ")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(starts.len(), 2, "{calls}");
    for s in &starts {
        let line = calls[*s..].lines().next().unwrap_or("");
        assert!(
            line.contains(&format!(
                "--no-follow --install dev@{c} --from \"$HOME/.runyard-incoming\""
            )),
            "{line}"
        );
    }
    assert!(!calls.contains("sudo sh -c"), "{calls}");
    let first_follow = calls.find("sync-follow --events").expect(&calls);
    assert!(starts.iter().all(|s| *s < first_follow), "{calls}");
}

/// Two hosts that install in their sync. host-a's sudo gets no password as long as the file
/// `no-password` is there: like the real one it then ends with 1, and the job's file stays.
fn two_hosts_and_a_sudo_without_a_password(name: &str) -> (Fake, String) {
    let old = oldest_taken_over();
    let f = Fake::new(name);
    fake_sync(
        &f,
        &SYNC_STATE
            .replace("runyard 0.8.0", &format!("runyard {old}-DEV.24"))
            .replace(
                "RUNYARD-CONF",
                "RUNYARD-INSTALL\nRUNYARD-EVENTS\nRUNYARD-INSTALL-EVENTS\nRUNYARD-SYNC-INSTALL\nRUNYARD-CONF",
            ),
    );
    f.tool(
        "ssh",
        r#"echo "ssh $*" >> "$FAKE_DIR/calls.log"
case "$*" in *host-a*) h=a ;; *) h=b ;; esac
case "$*" in
  *RUNYARD-VERSION*) cat "$FAKE_DIR/state" ;;
  *" runyard --version") cat "$FAKE_DIR/after" ;;
  *mktemp*) cat > /dev/null; f=$(mktemp "$FAKE_DIR/up-$h.XXXXXX"); printf "/dev/shm/runyard-token.${f##*/}" ;;
  *"rm -f /dev/shm/"*) rm -f "$FAKE_DIR/${*##*runyard-token.}" ;;
  *"test -f /dev/shm/"*) test -f "$FAKE_DIR/${*##*runyard-token.}"; exit $? ;;
  *"cat > "*) cat > /dev/null ;;
  *"echo held"*) echo held; while read -r _; do :; done ;;
  *"sudo -n true") test -e "$FAKE_DIR/sudo-is-free"; exit $? ;;
  *"sudo -n runyard host sync-start"*) ;;
  *"sudo -k -S -p '' "*)
    read -r typed; echo "$h $typed" >> "$FAKE_DIR/typed"
    [ "$typed" = "$(cat "$FAKE_DIR/password-$h")" ] || { echo "sudo: Authentication failed, try again." >&2; exit 1; } ;;
  *"host sync-start"*)
    printf '[sudo] password for hostadmin: '
    if [ $h = a ] && [ -e "$FAKE_DIR/no-password" ]; then
      rm "$FAKE_DIR/no-password"; printf '\r\nsudo: timed out\r\n'; exit 1
    fi
    job=${*#*sync-start /dev/shm/runyard-token.}; rm "$FAKE_DIR/${job%% *}"; printf '\r\n' ;;
  *"sync-follow --events"*) printf '{"event":"ok","text":"install runyard"}\r\n' ;;
esac
exit 0"#,
    );
    f.published_dev();
    let c = head();
    fs::write(
        f.dir.join("after"),
        format!("runyard {old}-DEV.1 ({}, dev build)\n", &c[..7]),
    )
    .unwrap();
    fs::write(f.dir.join("no-password"), "").unwrap();
    f.write(
        "runyard.toml",
        &format!(
            "[defaults]\nversion = \"dev@{c}\"\nserve = [\"acme/BetaRun-dev\"]\n\n[hosts.host-a]\n\n[hosts.host-b]\n"
        ),
    );
    let file = f.root().join("runyard.toml").display().to_string();
    (f, file)
}

/// The calls that ask for a sudo password, and the host each went to.
fn sudo_asks(calls: &str) -> Vec<&str> {
    calls
        .lines()
        .filter(|l| l.contains("sudo runyard host sync-start "))
        .map(|l| if l.contains("host-a") { "a" } else { "b" })
        .collect()
}

#[test]
fn the_hosts_are_read_at_the_same_time() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-read-at-once");
    let ssh = f.dir.join("bin/ssh");
    // each host answers only once the other one was asked too
    let text = fs::read_to_string(&ssh).unwrap().replace(
        r#"*RUNYARD-VERSION*) cat "$FAKE_DIR/state" ;;"#,
        r#"*RUNYARD-VERSION*)
    : > "$FAKE_DIR/asked-$h"
    n=0
    until [ -e "$FAKE_DIR/asked-a" ] && [ -e "$FAKE_DIR/asked-b" ]; do
      n=$((n + 1)); [ $n -lt 200 ] || exit 1; sleep 0.1
    done
    cat "$FAKE_DIR/state" ;;"#,
    );
    assert!(text.contains("asked-a"));
    fs::write(&ssh, text).unwrap();
    // no --yes and no terminal: the plan only
    let (_, out, err) = f.run_dev(&["sync", "--file", &file]);
    assert!(!out.contains("skipped"), "{out}{err}");
    let (a, b) = (out.find("\nhost-a"), out.find("\nhost-b"));
    assert!(a.is_some() && a < b, "in the file's order: {out}{err}");
}

#[test]
fn every_host_is_made_ready_before_the_first_sudo_password() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-ready-first");
    let (code, out, err) = f.run_dev(&["sync", "--file", &file, "--yes"]);
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    // nothing is copied to a host once the first password was asked
    let first = calls
        .find("sudo runyard host sync-start ")
        .unwrap_or_else(|| panic!("{calls}{out}{err}"));
    let (before, after) = calls.split_at(first);
    for h in ["host-a", "host-b"] {
        let to = |what: &str| before.lines().any(|l| l.contains(h) && l.contains(what));
        assert!(to("mktemp") && to("/SHA256SUMS"), "{h}: {calls}");
    }
    assert!(
        !after.contains("mktemp") && !after.contains("cat > "),
        "{calls}"
    );
    // the host whose sudo got no password fails; the other one's sync runs. No terminal: no
    // question, and nobody is asked twice
    assert_eq!(code, 1, "{out}{err}");
    assert_eq!(sudo_asks(&calls), ["a", "b"], "{calls}");
    assert!(
        out.contains("host-a: sudo did not let the sync start there"),
        "{out}"
    );
    assert!(out.contains("host-b: "), "{out}");
    assert!(out.contains("not as declared: host-a."), "{out}");
    // no token and no job is left on a host
    assert!(
        !fs::read_dir(&f.dir).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("up-")),
        "{calls}"
    );
}

/// Questions, and what is typed at each.
type Answers<'a> = &'a [(&'a str, &'a str)];

/// `sync --yes` on a terminal of its own; each of `answers` is typed once its question was shown
/// after the one before. How it ended, and what the terminal showed.
fn sync_on_a_terminal(
    f: &Fake,
    file: &str,
    answers: Answers,
) -> (std::process::ExitStatus, String) {
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two descriptors; the null pointers ask for no name and defaults.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty");
    // SAFETY: both descriptors were just opened and are owned here only.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let mut c = Command::new(env!("CARGO_BIN_EXE_runyard"));
    c.args(["sync", "--file", file, "--yes"])
        .env(
            "PATH",
            format!(
                "{}:{}",
                f.dir.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env("FAKE_DIR", &f.dir)
        .env("HOME", f.dir.join("home"))
        .env("RUNYARD_TESTING", "1")
        .env("LC_ALL", "C")
        .env(
            "RUNYARD_DOWNLOAD_BASE",
            format!("file://{}", f.dir.join("rel").display()),
        )
        .env_remove("RUNYARD_FILE")
        .env_remove("RUNYARD_FLEET")
        .env_remove("XDG_CONFIG_HOME");
    let fd = std::os::fd::IntoRawFd::into_raw_fd(slave);
    // SAFETY: login_tty (setsid, ioctl, dup2, close) is all that runs between fork and exec.
    unsafe {
        c.pre_exec(move || match libc::login_tty(fd) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    let mut child = c.spawn().unwrap();
    // SAFETY: the parent's copy of the slave, used no more.
    unsafe { libc::close(fd) };
    let mut tty = fs::File::from(master);
    let (mut out, mut buf, mut said, mut seen) = (String::new(), [0u8; 4096], 0, 0);
    // reading ends with an error (Linux) or 0 (macOS) when the program has ended
    while let Ok(n) = tty.read(&mut buf) {
        if n == 0 {
            break;
        }
        out.push_str(&String::from_utf8_lossy(&buf[..n]));
        if let Some((question, answer)) = answers.get(said)
            && let Some(at) = out[seen..].find(question)
        {
            said += 1;
            seen += at + question.len();
            // the echo is off by the time the question stands there
            std::thread::sleep(std::time::Duration::from_millis(300));
            tty.write_all(format!("{answer}\n").as_bytes()).unwrap();
        }
    }
    let status = child.wait().unwrap();
    assert_eq!(said, answers.len(), "not asked:\n{out}");
    (status, out)
}

/// The passwords sudo takes on host-a and host-b.
fn sudo_takes(f: &Fake, a: &str, b: &str) {
    fs::write(f.dir.join("password-a"), a).unwrap();
    fs::write(f.dir.join("password-b"), b).unwrap();
}

/// The first question for each host.
const ASKED_A: &str = "sudo password for host-a (not stored): ";
const ASKED_B: &str = "sudo password for host-b (not stored): ";
/// The question after an answer that was empty or that sudo did not take.
const AGAIN_A: &str = "sudo password for host-a (Enter alone: leave this host out): ";
const AGAIN_B: &str = "sudo password for host-b (Enter alone: leave this host out): ";
/// Both hosts asked, with the same password.
const SAME_ON_BOTH: Answers = &[(ASKED_A, "hunter-2"), (ASKED_B, "hunter-2")];

/// Every password that reached a host's sudo, in order: the host and the password. The starts
/// come after the questions, on both hosts at the same time, so the last ones are sorted.
fn passwords_sent(f: &Fake, starts: usize) -> Vec<String> {
    let sent = fs::read_to_string(f.dir.join("typed")).unwrap_or_default();
    let mut sent: Vec<String> = sent.lines().map(str::to_string).collect();
    let questions = sent
        .len()
        .checked_sub(starts)
        .expect("a start without a password");
    sent[questions..].sort();
    sent
}

#[test]
fn each_host_is_asked_for_its_password_before_anything_is_made_ready() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-same-password");
    // the same password on both is no reason to send it to a host it was not typed for
    sudo_takes(&f, "hunter-2", "hunter-2");
    let (status, out) = sync_on_a_terminal(&f, &file, SAME_ON_BOTH);
    assert!(status.success(), "{out}");
    let how_many = out.find("2 hosts ask for a sudo password: host-a, host-b");
    assert!(how_many.is_some() && how_many < out.find(ASKED_A), "{out}");
    assert_eq!(out.matches("sudo password for host-").count(), 2, "{out}");
    assert!(out.contains("nothing more is asked"), "{out}");
    assert!(out.contains("time: reading the hosts "), "{out}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    // tried on each before a token or a build goes anywhere, and no start asks for one itself
    let tried: Vec<usize> = calls
        .match_indices("sudo -k -S -p '' true")
        .map(|x| x.0)
        .collect();
    assert_eq!(tried.len(), 2, "{calls}");
    let upload = calls.find("mktemp").expect(&calls);
    assert!(tried.iter().all(|t| *t < upload), "{calls}");
    assert_eq!(sudo_asks(&calls), [""; 0], "{calls}");
    let start = "sudo -k -S -p '' runyard host sync-start ";
    assert_eq!(calls.matches(start).count(), 2, "{calls}");
    // a session is held on each host before its files are put there
    for h in ["host-a", "host-b"] {
        let at = |what: &str| {
            calls
                .lines()
                .position(|l| l.contains(h) && l.contains(what))
                .expect(&calls)
        };
        assert!(at("echo held") < at("mktemp"), "{calls}");
    }
    assert_eq!(calls.matches("sync-follow --events").count(), 2, "{calls}");
    // the password is on no command line and not on the terminal
    assert!(
        !calls.contains("hunter-2") && !out.contains("hunter-2"),
        "{calls}{out}"
    );
    // no token and no job is left on a host
    assert!(
        !fs::read_dir(&f.dir).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("up-")),
        "{calls}"
    );
}

#[test]
fn a_password_goes_only_to_the_host_it_was_typed_for() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-two-passwords");
    sudo_takes(&f, "one", "two");
    let (status, out) = sync_on_a_terminal(&f, &file, &[(ASKED_A, "one"), (ASKED_B, "two")]);
    assert!(status.success(), "{out}");
    // tried on its host, then used for the start there
    assert_eq!(
        passwords_sent(&f, 2),
        ["a one", "b two", "a one", "b two"],
        "{out}"
    );
}

#[test]
fn a_wrong_password_is_asked_for_again_before_the_next_host() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-wrong-password");
    // what is wrong on host-a is right on host-b: it is not tried there
    sudo_takes(&f, "one", "two");
    let (status, out) = sync_on_a_terminal(
        &f,
        &file,
        &[
            (ASKED_A, "two"),
            (AGAIN_A, "one"),
            (ASKED_B, "wrong"),
            (AGAIN_B, "two"),
        ],
    );
    assert!(status.success(), "{out}");
    assert_eq!(
        passwords_sent(&f, 2),
        ["a two", "a one", "b wrong", "b two", "a one", "b two"],
        "{out}"
    );
    for h in ["host-a", "host-b"] {
        let said = format!("{h}: sudo did not take it");
        assert_eq!(out.matches(&said).count(), 1, "{out}");
    }
}

#[test]
fn a_host_is_left_out_after_three_more_wrong_passwords() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-wrong-four-times");
    sudo_takes(&f, "one", "two");
    let (status, out) = sync_on_a_terminal(
        &f,
        &file,
        &[
            (ASKED_A, "w1"),
            (AGAIN_A, "w2"),
            (AGAIN_A, "w3"),
            (AGAIN_A, "w4"),
            (ASKED_B, "two"),
        ],
    );
    assert_eq!(status.code(), Some(1), "{out}");
    assert_eq!(
        passwords_sent(&f, 1),
        ["a w1", "a w2", "a w3", "a w4", "b two", "b two"],
        "{out}"
    );
    assert!(out.contains("not as declared: host-a."), "{out}");
}

#[test]
fn a_host_without_a_password_is_left_out_and_the_others_go_on() {
    // left out: host-a after an empty answer, or host-b after a wrong one
    let cases: [(&str, &str, &str, Answers, &[&str]); 2] = [
        (
            "sync-leave-out-first",
            "host-a",
            "host-b",
            &[(ASKED_A, ""), (AGAIN_A, ""), (ASKED_B, "two")],
            &["b two", "b two"],
        ),
        (
            "sync-leave-out-last",
            "host-b",
            "host-a",
            &[(ASKED_A, "one"), (ASKED_B, "wrong"), (AGAIN_B, "")],
            &["a one", "b wrong", "a one"],
        ),
    ];
    for (name, left_out, other, answers, sent) in cases {
        let (f, file) = two_hosts_and_a_sudo_without_a_password(name);
        sudo_takes(&f, "one", "two");
        let (status, out) = sync_on_a_terminal(&f, &file, answers);
        assert_eq!(status.code(), Some(1), "{out}");
        assert_eq!(passwords_sent(&f, 1), sent, "{out}");
        let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
        let ready = |h: &str| calls.lines().any(|l| l.contains(h) && l.contains("mktemp"));
        assert!(ready(other) && !ready(left_out), "{calls}");
        assert!(
            out.contains(&format!("{left_out}: no password that sudo takes there")),
            "{out}"
        );
        assert!(
            out.contains(&format!("not as declared: {left_out}.")),
            "{out}"
        );
    }
}

#[test]
fn without_any_password_nothing_is_changed() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-give-up");
    sudo_takes(&f, "one", "one");
    let (status, out) = sync_on_a_terminal(
        &f,
        &file,
        &[(ASKED_A, ""), (AGAIN_A, ""), (ASKED_B, ""), (AGAIN_B, "")],
    );
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(out.contains("no host has a password"), "{out}");
    assert_eq!(passwords_sent(&f, 0), [""; 0], "{out}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    for not in ["mktemp", "variable set", "variable delete"] {
        assert!(!calls.contains(not), "{not}: {calls}");
    }
}

#[test]
fn hosts_whose_sudo_asks_for_no_password_are_not_asked_for() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-no-password-needed");
    fs::write(f.dir.join("sudo-is-free"), "").unwrap();
    let (status, out) = sync_on_a_terminal(&f, &file, &[]);
    assert!(status.success(), "{out}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    let start = "sudo -n runyard host sync-start ";
    assert_eq!(calls.matches(start).count(), 2, "{calls}");
    assert!(!out.contains("sudo password"), "{out}");
}

#[test]
fn only_the_host_whose_sudo_asks_is_asked_for() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-one-asks");
    fs::write(f.dir.join("sudo-is-free"), "").unwrap();
    let ssh = f.dir.join("bin/ssh");
    let text = fs::read_to_string(&ssh).unwrap();
    let free = r#"*"sudo -n true") "#;
    assert!(text.contains(free));
    fs::write(&ssh, text.replace(free, &format!("{free}[ $h = a ] && "))).unwrap();
    sudo_takes(&f, "one", "two");
    let (status, out) = sync_on_a_terminal(&f, &file, &[(ASKED_B, "two")]);
    assert!(status.success(), "{out}");
    assert!(!out.contains("sudo password for host-a"), "{out}");
    // one question needs no list
    assert!(!out.contains("ask for a sudo password"), "{out}");
    assert_eq!(passwords_sent(&f, 1), ["b two", "b two"], "{out}");
}

#[test]
fn an_empty_answer_is_asked_again_once() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-empty-answer");
    sudo_takes(&f, "hunter-2", "hunter-2");
    let (status, out) = sync_on_a_terminal(
        &f,
        &file,
        &[(ASKED_A, ""), (AGAIN_A, "hunter-2"), (ASKED_B, "hunter-2")],
    );
    assert!(status.success(), "{out}");
    assert_eq!(out.matches("that was empty").count(), 1, "{out}");
}

#[test]
fn an_enter_from_before_the_question_is_no_answer() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-typed-ahead");
    sudo_takes(&f, "hunter-2", "hunter-2");
    // the question comes some time after the plan was shown, and Enter is typed in between
    let ssh = f.dir.join("bin/ssh");
    let text = fs::read_to_string(&ssh).unwrap();
    let free = r#"*"sudo -n true") "#;
    assert!(text.contains(free));
    fs::write(&ssh, text.replace(free, &format!("{free}sleep 2; "))).unwrap();
    let (status, out) = sync_on_a_terminal(
        &f,
        &file,
        &[
            ("CI_RUNS_ON=", ""),
            (ASKED_A, "hunter-2"),
            (ASKED_B, "hunter-2"),
        ],
    );
    assert!(status.success(), "{out}");
    assert!(!out.contains("that was empty"), "{out}");
}

/// The ssh of `two_hosts_and_a_sudo_without_a_password`, which can also hold a connection for
/// others (-M) as the real one does: it stays, listening on its control socket, until it is told
/// to end, and an ssh that is given that path connects by itself only when nothing is there, or
/// when the host refuses the session: with the file `one-session-<h>`, one beside the held one.
/// To connect by itself, it needs its way there (ProxyCommand=false is none). Each connection is
/// a line of `connections`: the host, and `shared` or `own`.
fn ssh_that_shares_connections(f: &Fake) {
    let ssh = f.dir.join("bin/ssh");
    let host = "case \"$*\" in *host-a*) h=a ;; *) h=b ;; esac\n";
    let text = fs::read_to_string(&ssh).unwrap();
    assert!(text.contains(host));
    let shares = r#"p=
all=$*
case "$all" in *ControlPath=*) p=${all#*ControlPath=}; p=${p%% *} ;; esac
case "$*" in
  "-M "*)
    echo "$h shared" >> "$FAKE_DIR/connections"
    echo "$$ $p" >> "$FAKE_DIR/masters"
    # as ssh does: it listens before the socket has its name
    exec perl -MSocket -e '
      my $p = shift;
      $SIG{TERM} = sub { unlink $p, "$p.new"; exit 255 };
      my $s;
      socket($s, PF_UNIX, SOCK_STREAM, 0) && bind($s, sockaddr_un("$p.new"))
        && listen($s, 16) && rename("$p.new", $p) or die "$p: $!";
      while (-e $p) {
        vec(my $r = "", fileno($s), 1) = 1;
        accept(my $c, $s) if select($r, undef, undef, 0.05) > 0;
      }
      exit 255' "$p" ;;
esac
over=
[ -z "$p" ] || [ ! -e "$p" ] || over=1
if [ -n "$over" ] && [ -e "$FAKE_DIR/one-session-$h" ]; then
  if kill -0 "$(cat "$FAKE_DIR/held-$h" 2>/dev/null)" 2>/dev/null; then over=; fi
  case "$*" in *"echo held"*) echo $$ > "$FAKE_DIR/held-$h" ;; esac
fi
if [ -z "$over" ]; then
  case "$*" in *ProxyCommand=false*) exit 255 ;; esac
  echo "$h own" >> "$FAKE_DIR/connections"
fi
"#;
    fs::write(&ssh, text.replace(host, &format!("{host}{shares}"))).unwrap();
}

/// The connections made, sorted; and that nothing of the shared ones is left.
fn connections_made(f: &Fake) -> Vec<String> {
    let masters = fs::read_to_string(f.dir.join("masters")).unwrap();
    assert_eq!(masters.lines().count(), 2, "{masters}");
    for l in masters.lines() {
        let (pid, socket) = l.split_once(' ').unwrap();
        let socket = std::path::Path::new(socket);
        assert!(!socket.parent().unwrap().exists(), "{socket:?} is left");
        // one that was told to end may take a moment
        let pid: i32 = pid.parse().unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // SAFETY: signal 0 only checks that the process exists.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(std::time::Instant::now() < end, "{pid} still runs");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    let made = fs::read_to_string(f.dir.join("connections")).unwrap();
    let mut made: Vec<String> = made.lines().map(str::to_string).collect();
    made.sort();
    made
}

/// The calls to a host that hold a connection for others, and the rest of them, in order.
fn masters_and_commands<'a>(calls: &'a str, host: &str) -> (Vec<&'a str>, Vec<&'a str>) {
    calls
        .lines()
        .filter(|l| l.starts_with("ssh ") && l.contains(&format!(" -- {host}")))
        .partition(|l| l.starts_with("ssh -M "))
}

/// Whether an ssh reads no configuration, and then cannot connect by itself either.
fn without_config(call: &str) -> bool {
    let (options, _) = call.split_once(" -- ").unwrap();
    let no_file = options.contains(" -F /dev/null");
    let no_way = options.contains(" -o ProxyCommand=false");
    assert_eq!(no_file, no_way, "{call}");
    no_file
}

#[test]
fn a_sync_makes_one_connection_to_each_host() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-one-connection");
    ssh_that_shares_connections(&f);
    sudo_takes(&f, "hunter-2", "hunter-2");
    let (status, out) = sync_on_a_terminal(&f, &file, SAME_ON_BOTH);
    assert!(status.success(), "{out}");
    assert_eq!(connections_made(&f), ["a shared", "b shared"], "{out}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    assert_eq!(calls.matches("sync-follow --events").count(), 2, "{calls}");
    assert!(!calls.contains("hunter-2"), "{calls}");
    // the configuration is read for that connection only
    for h in ["host-a", "host-b"] {
        let (masters, commands) = masters_and_commands(&calls, h);
        assert!(masters.len() == 1 && commands.len() > 3, "{calls}");
        assert!(!without_config(masters[0]), "{calls}");
        assert!(commands.iter().all(|c| without_config(c)), "{calls}");
    }
}

#[test]
fn a_host_that_refuses_a_session_beside_the_held_one_is_synced_too() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-one-session");
    ssh_that_shares_connections(&f);
    sudo_takes(&f, "hunter-2", "hunter-2");
    fs::write(f.dir.join("one-session-a"), "").unwrap();
    let (status, out) = sync_on_a_terminal(&f, &file, SAME_ON_BOTH);
    assert!(status.success(), "{out}");
    let made = connections_made(&f);
    let count = |what: &str| made.iter().filter(|m| *m == what).count();
    assert_eq!((count("a shared"), count("b shared")), (1, 1), "{made:?}");
    assert!(count("a own") > 3 && count("b own") == 0, "{made:?}");
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    // tried once beside the held session; from then on ssh can connect by itself
    let (_, commands) = masters_and_commands(&calls, "host-a");
    let held = commands.iter().position(|c| c.contains("echo held"));
    let (before, after) = commands.split_at(held.expect(&calls) + 1);
    assert!(before.iter().all(|c| without_config(c)), "{calls}");
    assert!(after[0].ends_with(" -- host-a true"), "{calls}");
    assert!(without_config(after[0]) && after.len() > 4, "{calls}");
    assert!(!after[1..].iter().any(|c| without_config(c)), "{calls}");
    let (_, commands) = masters_and_commands(&calls, "host-b");
    assert!(commands.iter().all(|c| without_config(c)), "{calls}");
}

#[test]
fn a_host_whose_shared_connection_ended_is_reached_by_each_command_itself() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-connection-ended");
    ssh_that_shares_connections(&f);
    sudo_takes(&f, "hunter-2", "hunter-2");
    // host-a's ends once its state was read
    let ssh = f.dir.join("bin/ssh");
    let text = fs::read_to_string(&ssh).unwrap();
    let read = r#"*RUNYARD-VERSION*) cat "$FAKE_DIR/state" ;;"#;
    assert!(text.contains(read));
    let ends = r#"*RUNYARD-VERSION*) cat "$FAKE_DIR/state"; [ $h = b ] || rm "$p" ;;"#;
    fs::write(&ssh, text.replace(read, ends)).unwrap();
    let (status, out) = sync_on_a_terminal(&f, &file, SAME_ON_BOTH);
    assert!(status.success(), "{out}");
    let made = connections_made(&f);
    let count = |what: &str| made.iter().filter(|m| *m == what).count();
    assert_eq!((count("a shared"), count("b shared")), (1, 1), "{made:?}");
    assert!(count("a own") > 3 && count("b own") == 0, "{made:?}");
    // they read the configuration again, to find the way
    let calls = fs::read_to_string(f.dir.join("calls.log")).unwrap();
    let (_, commands) = masters_and_commands(&calls, "host-a");
    // (the first line of what reads the state)
    let read = commands
        .iter()
        .position(|c| c.contains("v=$(runyard --version"));
    let after = &commands[read.expect(&calls) + 1..];
    assert!(after.len() > 3, "{calls}");
    assert!(!after.iter().any(|c| without_config(c)), "{calls}");
    let (_, commands) = masters_and_commands(&calls, "host-b");
    assert!(commands.iter().all(|c| without_config(c)), "{calls}");
}

#[test]
fn ctrl_c_ends_the_shared_connections_too() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-connection-ctrl-c");
    ssh_that_shares_connections(&f);
    let (status, out) = sync_on_a_terminal(&f, &file, &[(ASKED_A, "\u{3}")]);
    // it ends as Ctrl-C ends any program
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    assert_eq!(signal, Some(libc::SIGINT), "{out}");
    assert_eq!(connections_made(&f), ["a shared", "b shared"], "{out}");
}

#[test]
fn what_is_done_on_each_host_is_said_while_it_is_made_ready() {
    let (f, file) = two_hosts_and_a_sudo_without_a_password("sync-progress");
    fs::remove_file(f.dir.join("no-password")).unwrap();
    // not a terminal
    let (code, out, err) = f.run_dev(&["sync", "--file", &file, "--yes"]);
    assert_eq!(code, 0, "{out}{err}");
    let prepare = &out[out.find("\nprepare\n").expect(&out)..out.rfind("\nhost-a\n").expect(&out)];
    let at = |what: &str| {
        prepare
            .find(what)
            .unwrap_or_else(|| panic!("no {what:?} in:\n{out}"))
    };
    let got = at(" from GitHub and checking it\n");
    for h in ["host-a", "host-b"] {
        let tokens = at(&format!("  {h}: 3 tokens from GitHub\n"));
        let copy = at(&format!("  {h}: copying "));
        let ready = at(&format!("  ok {h}: ready\n"));
        assert!(got < tokens && tokens < copy && copy < ready, "{out}");
    }
    assert_eq!(prepare.matches(" MiB)\n").count(), 2, "{out}");
}
