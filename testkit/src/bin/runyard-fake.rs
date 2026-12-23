//! Stand-ins for system programs, for runyard's integration tests. The program acts as the one it
//! is called as (the file name of argv[0]); its state lives in the directory $FAKE.
//!
//! - systemctl (the runner host's systemd, as on the first real host: systemd 259): units are
//!   lines of $FAKE/active (running) and $FAKE/enabled (default: the active ones); a unit in
//!   $FAKE/frozen-units is frozen. `stop` of a frozen unit changes nothing and still succeeds (as
//!   the real one did), `freeze` of a unit that is not active fails. Every start, stop, freeze and
//!   thaw is appended to $FAKE/log. $FAKE/announce-on-freeze and announce-on-stop name a unit for
//!   which a job is logged in its journal at that moment, once (the race a drain must handle).
//!   `show -p User|InvocationID|FreezerState --value UNIT` answer user-<key>, inv-<key>, and
//!   frozen or running.
//!   Every call is also appended to $FAKE/calls as `systemctl ARGS`. When $FAKE/states exists,
//!   units are its "UNIT STATE" lines instead (systemctl_states).
//! - journalctl -u UNIT: the lines of $FAKE/journal-UNIT.
//! - pgrep -u USER ...: succeeds if USER is a line of $FAKE/busy (it has a Runner.Worker); any
//!   other call runs the real pgrep.
//! - apt-get (see apt_get) and dpkg (succeeds); `systemctl reboot` is logged as "reboot".
//! - getent: succeeds unless FAKE_DNS is set to something other than "ok" (name resolution).
//! - bootstrap: the stand-in of the update (RUNYARD_UPDATE_BOOTSTRAP); see `bootstrap`.
//! - echo-args: prints "ran: ARGS".
//! - bootstrap.sh SECONDS: the update of versions before 0.7, recognised by that name: waits.
//! - curl: appends a line to $FAKE_COUNT for each call and succeeds from the
//!   $FAKE_CURL_OK_AFTER-th call on (default 1), so that a test sees how often it was tried.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv0 = std::env::args().next().unwrap_or_default();
    let me = Path::new(&argv0)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if me == "sync-step" {
        return ExitCode::from(sync_step(&args()));
    }
    if me == "bootstrap" {
        return ExitCode::from(bootstrap(&args()));
    }
    if me == "bootstrap.sh" {
        // the update of versions before 0.7 (`bash bootstrap.sh`): waits ARG seconds
        let secs: u64 = args().first().and_then(|a| a.parse().ok()).unwrap_or(30);
        std::thread::sleep(std::time::Duration::from_secs(secs));
        return ExitCode::SUCCESS;
    }
    if me == "echo-args" {
        println!("ran: {}", args().join(" "));
        return ExitCode::SUCCESS;
    }
    let ok = match me.as_str() {
        "systemctl" if fake("unit-mode").exists() => systemctl_unit(&args()),
        "systemctl" => systemctl(&args()),
        "systemd-run" => systemd_run(&args()),
        "journalctl" => journalctl(&args()),
        "pgrep" => pgrep(&args()),
        "getent" => std::env::var("FAKE_DNS").map_or(true, |v| v == "ok"),
        "curl" => curl(),
        "apt-get" => apt_get(&args()),
        "dpkg" => true,
        other => {
            eprintln!("runyard-fake: no stand-in named {other}");
            false
        }
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn curl() -> bool {
    let Ok(count) = std::env::var("FAKE_COUNT") else {
        return true;
    };
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&count)
    {
        let _ = writeln!(f, "x");
    }
    let calls = fs::read_to_string(&count).map_or(0, |t| t.lines().count());
    let after = std::env::var("FAKE_CURL_OK_AFTER")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    calls >= after
}

fn args() -> Vec<String> {
    std::env::args().skip(1).collect()
}

fn fake(name: &str) -> std::path::PathBuf {
    Path::new(&std::env::var("FAKE").unwrap_or_default()).join(name)
}

fn lines(name: &str) -> Vec<String> {
    fs::read_to_string(fake(name))
        .map(|t| t.lines().map(String::from).collect())
        .unwrap_or_default()
}

fn has(name: &str, line: &str) -> bool {
    lines(name).iter().any(|l| l == line)
}

fn append(name: &str, line: &str) {
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(fake(name))
    {
        let _ = writeln!(f, "{line}");
    }
}

fn remove(name: &str, line: &str) {
    let rest: Vec<String> = lines(name).into_iter().filter(|l| l != line).collect();
    let mut text = rest.join("\n");
    if !rest.is_empty() {
        text.push('\n');
    }
    let _ = fs::write(fake(name), text);
}

/// Log a job in UNIT's journal if `file` names it, once.
fn announce(file: &str, unit: &str) {
    if has(file, unit) {
        append(
            &format!("journal-{unit}"),
            &format!("{}: Running job: slipped", now()),
        );
        let _ = fs::rename(fake(file), fake(&format!("{file}.done")));
    }
}

fn now() -> String {
    let o = std::process::Command::new("date")
        .args(["-u", "+%Y-%m-%d %H:%M:%SZ"])
        .output();
    o.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn systemctl(a: &[String]) -> bool {
    append("calls", &format!("systemctl {}", a.join(" ")));
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    let a = match a.as_slice() {
        ["--no-block", rest @ ..] => rest,
        all => all,
    };
    if fake("states").exists() {
        return systemctl_states(a);
    }
    match a {
        ["list-units", ..] => {
            print!("{}", fs::read_to_string(fake("active")).unwrap_or_default());
            true
        }
        ["list-unit-files", ..] => {
            let t = fs::read_to_string(fake("enabled"))
                .or_else(|_| fs::read_to_string(fake("active")))
                .unwrap_or_default();
            print!("{t}");
            true
        }
        ["show", "-p", prop, ..] => {
            let u = a.last().copied().unwrap_or("");
            let name = u
                .strip_prefix("runyard-runner@")
                .and_then(|r| r.strip_suffix(".service"))
                .unwrap_or(u);
            match *prop {
                "User" => println!("user-{name}"),
                "InvocationID" => println!("inv-{name}"),
                "FreezerState" => println!(
                    "{}",
                    if has("frozen-units", u) {
                        "frozen"
                    } else {
                        "running"
                    }
                ),
                _ => println!(),
            }
            true
        }
        ["show", ..] => {
            println!();
            true
        }
        ["stop", u, ..] => {
            if has("frozen-units", u) {
                append("log", &format!("stop-while-frozen {u}"));
                return true;
            }
            announce("announce-on-stop", u);
            remove("active", u);
            remove("frozen-units", u);
            append("log", &format!("stop {u}"));
            true
        }
        ["start", u, ..] => {
            // a unit named in $FAKE/start-skips stays inactive (its ExecCondition skipped the start)
            if !has("active", u) && !has("start-skips", u) {
                append("active", u);
            }
            append("log", &format!("start {u}"));
            true
        }
        ["freeze", u, ..] => {
            if !has("active", u) {
                eprintln!("Failed to freeze unit {u}: Unit {u} is not active.");
                return false;
            }
            append("frozen-units", u);
            append("log", &format!("freeze {u}"));
            announce("announce-on-freeze", u);
            true
        }
        ["thaw", u, ..] => {
            remove("frozen-units", u);
            append("log", &format!("thaw {u}"));
            true
        }
        ["is-active", "-q", u, ..] => has("active", u),
        ["is-active", u, ..] => {
            if has("active", u) {
                println!("active");
                true
            } else {
                println!("inactive");
                false
            }
        }
        ["is-enabled", "-q", u, ..] | ["is-enabled", u, ..] => has("enabled", u),
        ["reboot", ..] => {
            append("log", "reboot");
            true
        }
        _ => true,
    }
}

/// systemd-run: the command (after the options; -p takes a value) runs in its own session, with
/// this environment and the variables of `--setenv=K=V` (HOME excepted). Like systemd, it expands
/// $VAR and ${VAR} in the command line from the unit's empty environment: a word that is only a
/// variable is dropped, a ${VAR} inside a word becomes empty (a stand-in that passed the words
/// through once hid exactly that bug). All its arguments go to $FAKE/sdargs, the command's
/// arguments as given to $FAKE/unitargv, as run to $FAKE/unitcmd, its pid to $FAKE/unitpid.
fn systemd_run(a: &[String]) -> bool {
    let _ = fs::write(fake("sdargs"), a.join("\n") + "\n");
    let mut set = Vec::new();
    let mut i = 0;
    while let Some(x) = a.get(i) {
        if !x.starts_with('-') {
            break;
        }
        if let Some(kv) = x.strip_prefix("--setenv=")
            && let Some((k, v)) = kv.split_once('=')
            && k != "HOME"
        {
            set.push((k.to_string(), v.to_string()));
        }
        i += if x == "-p" { 2 } else { 1 };
    }
    let given = a.get(i..).unwrap_or_default();
    let _ = fs::write(fake("unitargv"), given.join("\n") + "\n");
    let cmd: Vec<String> = given
        .iter()
        .filter(|w| !is_variable(w))
        .map(|w| strip_braced(w))
        .collect();
    let _ = fs::write(fake("unitcmd"), cmd.join(" ") + "\n");
    let child = std::process::Command::new("setsid")
        .args(&cmd)
        .envs(set)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        Ok(c) => {
            let _ = fs::write(fake("unitpid"), c.id().to_string());
            true
        }
        Err(_) => false,
    }
}

fn is_name(v: &str) -> bool {
    v.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `$NAME`, the whole word.
fn is_variable(w: &str) -> bool {
    w.strip_prefix('$').is_some_and(is_name)
}

/// The word with every `${NAME}` removed.
fn strip_braced(w: &str) -> String {
    let mut out = String::new();
    let mut rest = w;
    while let Some(at) = rest.find("${") {
        let tail = &rest[at + 2..];
        match tail.find('}') {
            Some(end) if is_name(&tail[..end]) => {
                out.push_str(&rest[..at]);
                rest = &tail[end + 1..];
            }
            _ => {
                out.push_str(&rest[..at + 2]);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

static TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERM.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The stand-in of the update's bootstrap: exits 1 at once if SILENT is set; otherwise prints
/// "step one (args: ARGS) color=C", waits STEP_SECONDS (default 0), prints "step two", writes
/// "EXIT_CODE now" to $RUNYARD_UPDATE_RESULT, creates $FAKE/finished and exits EXIT_CODE
/// (default 0). On SIGTERM it prints "runners started again" and records and exits 143, as the
/// real one does. Each run is also logged as "bootstrap ran" in $FAKE/steps.log.
fn bootstrap(a: &[String]) -> u8 {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    if !env("SILENT").is_empty() {
        return 1;
    }
    append("steps.log", "bootstrap ran");
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
    }
    let result = |code: &str| {
        let r = env("RUNYARD_UPDATE_RESULT");
        if !r.is_empty() {
            let _ = fs::write(r, format!("{code} now\n"));
        }
    };
    let color = std::env::var("RUNYARD_FORCE_COLOR").unwrap_or_else(|_| "0".into());
    let color = if color.is_empty() { "0".into() } else { color };
    println!("step one (args: {}) color={color}", a.join(" "));
    let _ = std::io::stdout().flush();
    let secs: f64 = env("STEP_SECONDS").parse().unwrap_or(0.0);
    let until = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
    while std::time::Instant::now() < until {
        if TERM.load(std::sync::atomic::Ordering::SeqCst) {
            println!("runners started again");
            result("143");
            return 143;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    println!("step two");
    let code: u8 = env("EXIT_CODE").parse().unwrap_or(0);
    result(&code.to_string());
    let _ = fs::write(fake("finished"), "");
    code
}

/// Whether `unit` (with or without .service) is the one systemd_run started (its --unit=); any
/// unit when it was started without a name.
fn is_started_unit(unit: &str) -> bool {
    let args = fs::read_to_string(fake("sdargs")).unwrap_or_default();
    match args.lines().find_map(|l| l.strip_prefix("--unit=")) {
        Some(started) => started.trim_end_matches(".service") == unit.trim_end_matches(".service"),
        None => true,
    }
}

fn unit_alive() -> Option<i32> {
    let pid: i32 = fs::read_to_string(fake("unitpid"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        .then_some(pid)
}

/// systemctl for the unit systemd_run started ($FAKE/unit-mode exists): is-active, stop
/// (SIGTERM, then wait until it is gone), list-units and list-unit-files ($FAKE/active and
/// $FAKE/enabled), is-enabled (a runner unit if in $FAKE/enabled, a timer only if
/// $FAKE/timer-installed exists); anything else succeeds.
fn systemctl_unit(a: &[String]) -> bool {
    match a.first().map(String::as_str) {
        Some("is-active") => {
            // as systemd: only the unit that was started is active, not every unit asked about
            let asked = a.iter().skip(1).find(|x| !x.starts_with('-'));
            if unit_alive().is_some() && asked.is_none_or(|u| is_started_unit(u)) {
                println!("active");
                true
            } else {
                println!("inactive");
                false
            }
        }
        Some("stop") => {
            if let Some(pid) = unit_alive() {
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .status();
                while unit_alive().is_some() {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            true
        }
        Some("list-units") => {
            print!("{}", fs::read_to_string(fake("active")).unwrap_or_default());
            true
        }
        Some("list-unit-files") => {
            print!(
                "{}",
                fs::read_to_string(fake("enabled")).unwrap_or_default()
            );
            true
        }
        // a runner unit: enabled if listed in $FAKE/enabled; a timer: if it was installed
        Some("is-enabled") => a
            .iter()
            .skip(1)
            .find(|x| !x.starts_with('-'))
            .is_some_and(|u| {
                if u.starts_with("runyard-runner@") {
                    has("enabled", u)
                } else {
                    fake("timer-installed").exists()
                }
            }),
        _ => true,
    }
}

/// The commands sync's steps run (RUNYARD_SYNC_PROGRAM): each call goes to $FAKE/steps.log
/// with the content of every token file after it; a successful remove deletes the runner's
/// record; a runner with $FAKE/busy-<name> stays busy (exit 3) that many more tries; `host
/// install` fails when $FAKE/fail-install exists; STEP_RC is the exit code otherwise.
fn sync_step(a: &[String]) -> u8 {
    let mut line = a.join(" ");
    for w in a.windows(2) {
        if let [flag, path] = w
            && (flag == "--token-file" || flag == "--removal-token-file")
        {
            let t = fs::read_to_string(path).unwrap_or_default();
            line.push_str(&format!(" [{flag}={}]", t.trim()));
        }
    }
    append("steps.log", &line);
    println!(
        "step: {} {}",
        a.first().map(String::as_str).unwrap_or(""),
        a.get(1).map(String::as_str).unwrap_or("")
    );
    // $FAKE/fail-install: `host install` fails
    if a.get(..2) == Some(&["host".to_string(), "install".to_string()][..])
        && fake("fail-install").exists()
    {
        return 1;
    }
    // $FAKE/fail-add names a repository whose `add` fails
    if a.first().map(String::as_str) == Some("add")
        && fs::read_to_string(fake("fail-add"))
            .is_ok_and(|r| Some(r.trim()) == a.get(1).map(String::as_str))
    {
        return 1;
    }
    if a.first().map(String::as_str) == Some("remove") {
        let name = a.get(1).cloned().unwrap_or_default();
        let b = fake(&format!("busy-{name}"));
        if let Some(n) = fs::read_to_string(&b)
            .ok()
            .and_then(|t| t.trim().parse::<u32>().ok())
            .filter(|n| *n > 0)
        {
            let _ = fs::write(&b, (n - 1).to_string());
            return 3;
        }
        if let Ok(records) = std::env::var("RUNYARD_RECORDS") {
            let _ = fs::remove_file(Path::new(&records).join(format!("{name}.json")));
        }
        if a.iter().any(|x| x == "--token-file")
            && let Some(last) = a.last()
        {
            let _ = fs::remove_file(last);
        }
    }
    std::env::var("STEP_RC")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// apt-get: every call is appended to $FAKE/apt; `-s full-upgrade` prints $FAKE/upgradable; a
/// real full-upgrade with FAKE_NEEDS_REBOOT set leaves $FAKE/reboot-required (and .pkgs).
fn apt_get(a: &[String]) -> bool {
    append("apt", &format!("apt-get {}", a.join(" ")));
    let full = a.iter().any(|x| x == "full-upgrade");
    if full && a.iter().any(|x| x == "-s") {
        print!(
            "{}",
            fs::read_to_string(fake("upgradable")).unwrap_or_default()
        );
    } else if full && std::env::var_os("FAKE_NEEDS_REBOOT").is_some() {
        let _ = fs::write(fake("reboot-required"), "");
        let _ = fs::write(fake("reboot-required.pkgs"), "linux-image\n");
    }
    true
}

/// The state of `unit` in $FAKE/states ("UNIT STATE" lines).
fn state_of(unit: &str) -> Option<String> {
    fs::read_to_string(fake("states"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            let (u, st) = l.split_once(' ')?;
            (u == unit).then(|| st.trim().to_string())
        })
}

fn set_state(unit: &str, state: &str) {
    let mut lines: Vec<String> = fs::read_to_string(fake("states"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split(' ').next() != Some(unit))
        .map(String::from)
        .collect();
    lines.push(format!("{unit} {state}"));
    let _ = fs::write(fake("states"), lines.join("\n") + "\n");
}

/// systemctl over unit states ($FAKE/states exists): units are "UNIT STATE" lines (active,
/// activating, inactive); start makes a unit activating (its ExecCondition, `host seat-check`, then decides),
/// stop inactive. Users are user-<key> of runyard-runner@<key>.service.
fn systemctl_states(a: &[&str]) -> bool {
    let all = fs::read_to_string(fake("states")).unwrap_or_default();
    let rows: Vec<(&str, &str)> = all.lines().filter_map(|l| l.split_once(' ')).collect();
    match a {
        ["list-units", rest @ ..] => {
            let active_only = rest.iter().any(|x| x.contains("--state=active"));
            for (u, st) in rows {
                if active_only {
                    if st == "active" {
                        println!("{u}");
                    }
                } else {
                    println!("{u} loaded {st} running");
                }
            }
            true
        }
        ["list-unit-files", ..] => {
            for (u, _) in rows {
                println!("{u} enabled");
            }
            true
        }
        ["show", "-p", prop, ..] => {
            let u = a.last().copied().unwrap_or("");
            match *prop {
                "User" => {
                    let n = u
                        .strip_prefix("runyard-runner@")
                        .unwrap_or(u)
                        .trim_end_matches(".service");
                    println!("user-{n}");
                }
                "InvocationID" => println!("inv-{u}"),
                // the unit's cgroup, relative to RUNYARD_CGROUP_ROOT: $FAKE/cgroup-UNIT
                "ControlGroup" => println!(
                    "{}",
                    fs::read_to_string(fake(&format!("cgroup-{u}")))
                        .unwrap_or_default()
                        .trim()
                ),
                _ => println!(),
            }
            true
        }
        ["is-active", "-q", u, ..] => state_of(u).as_deref() == Some("active"),
        ["is-active", u, ..] => {
            let st = state_of(u).unwrap_or_else(|| "inactive".into());
            println!("{st}");
            st == "active"
        }
        ["freeze", u, ..] => {
            append("log", &format!("freeze {u}"));
            announce("announce-on-freeze", u);
            true
        }
        ["thaw", u, ..] => {
            append("log", &format!("thaw {u}"));
            true
        }
        ["stop", u, ..] => {
            append("log", &format!("stop {u}"));
            set_state(u, "inactive");
            true
        }
        ["start", u, ..] => {
            append("log", &format!("start {u}"));
            set_state(u, "activating");
            true
        }
        _ => true,
    }
}

fn journalctl(a: &[String]) -> bool {
    if let Some(i) = a.iter().position(|x| x == "-u")
        && let Some(u) = a.get(i + 1)
    {
        print!(
            "{}",
            fs::read_to_string(fake(&format!("journal-{u}"))).unwrap_or_default()
        );
    }
    true
}

fn pgrep(a: &[String]) -> bool {
    if let [flag, user, ..] = a
        && flag == "-u"
    {
        return has("busy", user);
    }
    std::process::Command::new("/usr/bin/pgrep")
        .args(a)
        .status()
        .is_ok_and(|s| s.success())
}
