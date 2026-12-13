//! Runner instances on this host: discovery, registration data, service and recent jobs.

use crate::sys::{self, Host};
use crate::target::{Target, valid_instance};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Instance {
    pub name: String,
    pub home: PathBuf,
    /// Registration from actions-runner/.runner, or why it could not be read.
    pub registration: Result<Registration, String>,
    /// systemd unit from actions-runner/.service, if the service was installed.
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Registration {
    pub url: String,
    pub runner_name: String,
}

impl Instance {
    pub fn user(&self) -> String {
        user_of(&self.name)
    }

    /// How people see this runner: `owner/repo #n`, or the instance name of a runner added
    /// before 0.10.
    pub fn display_name(&self) -> String {
        display_of(&self.name)
    }

    /// What to pass to `runyard add` for what this runner is registered to.
    pub fn target_arg(&self) -> String {
        match &self.registration {
            Ok(r) => Target::from_url(&r.url)
                .map(|t| t.arg())
                .unwrap_or_else(|| r.url.clone()),
            Err(_) => "<owner>/<repo>".to_string(),
        }
    }

    pub fn target_display(&self) -> String {
        match &self.registration {
            Ok(r) => Target::from_url(&r.url)
                .map(|t| t.display())
                .unwrap_or_else(|| r.url.clone()),
            Err(e) => format!("({e})"),
        }
    }
}

/// Parse actions-runner/.runner. The runner writes it as JSON with a UTF-8 byte order mark.
pub fn parse_runner_file(text: &str) -> Result<Registration, String> {
    let text = text.trim_start_matches('\u{feff}');
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!(".runner is not valid JSON: {e}"))?;
    let url = v
        .get("gitHubUrl")
        .and_then(|x| x.as_str())
        .ok_or(".runner has no gitHubUrl")?;
    let name = v.get("agentName").and_then(|x| x.as_str()).unwrap_or("?");
    Ok(Registration {
        url: url.to_string(),
        runner_name: name.to_string(),
    })
}

/// All instances under RUNYARD_ROOT, sorted by name.
pub fn discover(host: &Host) -> Result<Vec<Instance>, String> {
    let conf = host.conf()?;
    let root = host.p(conf.runner_root());
    let entries = match fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("cannot list {}: {e}", root.display())),
    };
    let mut out = vec![];
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_instance(&name) || !entry.path().is_dir() {
            continue;
        }
        out.push(load(host, &name, entry.path()));
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The Linux user of an instance: ry-... for a runner key (0.10), gha-<name> before.
pub fn user_of(inst: &str) -> String {
    match crate::runner_names::RunnerName::from_key(inst).filter(|_| crate::target::valid_key(inst))
    {
        Some(r) => r.user(),
        None => format!("gha-{inst}"),
    }
}

/// `owner/repo #n` for a runner key; the name itself for an older instance.
pub fn display_of(inst: &str) -> String {
    match crate::runner_names::RunnerName::from_key(inst).filter(|_| crate::target::valid_key(inst))
    {
        Some(r) => r.display(),
        None => inst.to_string(),
    }
}

/// `owner/repo #n` for a runner unit (runyard-runner@<key>.service); the unit name otherwise.
pub fn display_of_unit(unit: &str) -> String {
    unit.strip_prefix(crate::runner_names::UNIT_PREFIX)
        .and_then(|r| r.strip_suffix(".service"))
        .filter(|k| crate::target::valid_key(k))
        .map_or_else(|| unit.to_string(), display_of)
}

/// The unit a new instance gets: runyard-runner@<key>.service for a runner key, the unit name
/// of runyard before 0.10 otherwise.
pub fn unit_for(inst: &str) -> String {
    match crate::runner_names::RunnerName::from_key(inst).filter(|_| crate::target::valid_key(inst))
    {
        Some(r) => r.unit(),
        None => format!("actions.runner.lab-{inst}.service"),
    }
}

/// The instance a runner user belongs to: gha-<name>, or for an ry- user the runner key its
/// home directory is named after (checked against the user name derived from it).
pub fn instance_of_user(user: &str) -> Option<String> {
    if let Some(i) = user.strip_prefix("gha-") {
        return crate::target::valid_legacy(i).then(|| i.to_string());
    }
    if user.starts_with(crate::runner_names::USER_PREFIX) {
        let home = crate::host::clerk::hooks::passwd_home(user)?;
        let key = home.file_name()?.to_str()?.to_string();
        return (crate::target::valid_key(&key) && user_of(&key) == user).then_some(key);
    }
    None
}

/// systemctl patterns that match every runner unit (both naming schemes).
pub const UNIT_PATTERNS: [&str; 2] = ["actions.runner.*", "runyard-runner@*"];

/// A runner's unit, of either naming scheme.
pub fn is_runner_unit(u: &str) -> bool {
    valid_unit(u)
}

/// A unit of the template runyard-runner@.service (0.10).
pub fn is_template_unit(u: &str) -> bool {
    u.strip_prefix(crate::runner_names::UNIT_PREFIX)
        .and_then(|r| r.strip_suffix(".service"))
        .is_some_and(crate::target::valid_key)
}

/// A unit name that is safe to give to systemctl and to join to a directory (no slash, no "..").
pub fn valid_unit(u: &str) -> bool {
    if is_template_unit(u) {
        return true;
    }
    let Some(mid) = u
        .strip_prefix("actions.runner.")
        .and_then(|r| r.strip_suffix(".service"))
    else {
        return false;
    };
    !mid.is_empty()
        && mid.len() <= 201
        && !mid.starts_with('.')
        && !u.contains("..")
        && mid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._@-".contains(c))
}

/// Read a small regular file, not following a symbolic link and never blocking on a FIFO: the
/// runner directory belongs to the instance user, so any job can put anything there.
pub fn read_untrusted(path: &std::path::Path, max: u64) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut s = String::new();
    f.take(max).read_to_string(&mut s)?;
    Ok(s)
}

/// The unit of instance `name`: the root-owned record, or else (instances installed by svc.sh)
/// the name in actions-runner/.service if it is valid and systemd's unit file for it runs as this
/// instance's user.
pub fn unit_of(host: &Host, name: &str, runner_dir: &std::path::Path) -> Option<String> {
    unit_in(
        &host.p(sys::RECORDS),
        &host.p("/etc/systemd/system"),
        name,
        runner_dir,
    )
}

/// `unit_of` with explicit directories (the host code's paths, which tests move).
pub fn unit_in(
    records: &std::path::Path,
    systemd_dir: &std::path::Path,
    name: &str,
    runner_dir: &std::path::Path,
) -> Option<String> {
    let rec = records.join(format!("{name}.unit"));
    if let Ok(t) = read_untrusted(&rec, 512)
        && let Some(u) = t.lines().next().map(str::trim)
        && valid_unit(u)
    {
        return Some(u.to_string());
    }
    let t = read_untrusted(&runner_dir.join(".service"), 512).ok()?;
    let u = t.lines().next()?.trim().to_string();
    if !valid_unit(&u) {
        return None;
    }
    let unit_file = read_untrusted(&systemd_dir.join(&u), 65536).ok()?;
    unit_file
        .lines()
        .any(|l| l.trim() == format!("User={}", user_of(name)))
        .then_some(u)
}

pub fn load(host: &Host, name: &str, home: PathBuf) -> Instance {
    let rd = home.join("actions-runner");
    let registration = match read_untrusted(&rd.join(".runner"), 1 << 20) {
        Ok(t) => parse_runner_file(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err("not registered".to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Err("permission denied; run with sudo".to_string())
        }
        Err(e) => Err(format!("cannot read .runner: {e}")),
    };
    let unit = unit_of(host, name, &rd);
    Instance {
        name: name.to_string(),
        home,
        registration,
        unit,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServiceState {
    pub active: String,
    pub sub: String,
    /// systemd's FreezerState: "running", or "frozen" (and states on the way) when the unit's
    /// processes are held by the cgroup freezer; empty if systemd does not report it.
    pub freezer: String,
}

impl ServiceState {
    /// The unit's processes are held by the freezer: the runner keeps its GitHub session but
    /// takes and runs no job.
    pub fn frozen(&self) -> bool {
        !self.freezer.is_empty() && self.freezer != "running"
    }
}

pub fn service_state(unit: &str) -> Result<ServiceState, String> {
    let o = sys::capture(
        "systemctl",
        &[
            "show",
            unit,
            "-p",
            "ActiveState",
            "-p",
            "SubState",
            "-p",
            "FreezerState",
        ],
    );
    if !o.ok {
        return Err(format!("systemctl show failed: {}", o.stderr.trim()));
    }
    let kv = sys::parse_kv(&o.stdout);
    Ok(ServiceState {
        active: kv
            .get("ActiveState")
            .cloned()
            .unwrap_or_else(|| "unknown".into()),
        sub: kv
            .get("SubState")
            .cloned()
            .unwrap_or_else(|| "unknown".into()),
        freezer: kv.get("FreezerState").cloned().unwrap_or_default(),
    })
}

/// One job seen in the runner's log.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub name: String,
    pub started: String,
    /// None while the job is still running (or if its end was not logged).
    pub result: Option<String>,
    pub finished: Option<String>,
}

/// Parse the runner's console output (as written to the journal):
///   "2026-12-11 08:00:00Z: Running job: test (1)"
///   "2026-12-11 08:05:00Z: Job test (1) completed with result: Succeeded"
/// Returns jobs oldest first.
pub fn parse_jobs(log: &str) -> Vec<Job> {
    let mut jobs: Vec<Job> = vec![];
    for line in log.lines() {
        if let Some((ts, name)) = line.split_once(": Running job: ") {
            jobs.push(Job {
                name: name.trim().to_string(),
                started: ts.trim().to_string(),
                result: None,
                finished: None,
            });
        } else if let Some((ts, rest)) = line.split_once(": Job ")
            && let Some((name, result)) = rest.split_once(" completed with result: ")
        {
            let name = name.trim();
            if let Some(j) = jobs
                .iter_mut()
                .rev()
                .find(|j| j.name == name && j.result.is_none())
            {
                j.result = Some(result.trim().to_string());
                j.finished = Some(ts.trim().to_string());
            } else {
                jobs.push(Job {
                    name: name.to_string(),
                    started: "?".into(),
                    result: Some(result.trim().to_string()),
                    finished: Some(ts.trim().to_string()),
                });
            }
        }
    }
    jobs
}

/// Recent jobs of a unit, from the journal.
pub fn recent_jobs(unit: &str, lines: usize) -> Result<Vec<Job>, String> {
    let n = lines.to_string();
    let o = sys::capture(
        "journalctl",
        &["-u", unit, "-o", "cat", "--no-pager", "-n", &n],
    );
    if !o.ok {
        return Err(format!("journalctl failed: {}", o.stderr.trim()));
    }
    Ok(parse_jobs(&o.stdout))
}

pub const REJECTED: &str = "The runner registration has been deleted from the server";

/// True if the runner's last start ended with GitHub rejecting its sign-in (see clock.rs).
pub fn rejected_in_log(log: &str) -> bool {
    let rejected = log.rfind(REJECTED);
    let listening = log.rfind("Listening for Jobs");
    matches!((rejected, listening), (Some(r), l) if l.is_none_or(|l| r > l))
}

pub fn rejected_by_github(unit: &str) -> bool {
    let o = sys::capture(
        "journalctl",
        &["-u", unit, "-o", "cat", "--no-pager", "-n", "60"],
    );
    o.ok && rejected_in_log(&o.stdout)
}

/// The record written by `runyard add` (readable without root, used by --host).
pub fn record_path(host: &Host, name: &str) -> PathBuf {
    host.p(sys::RECORDS).join(format!("{name}.json"))
}

/// The record of a runner: `labels` are its own (besides the host's); `host_labels` the host's
/// labels it was registered with (the setting labels then).
pub fn write_record(
    host: &Host,
    inst: &str,
    url: &str,
    runner_name: &str,
    labels: &str,
    host_labels: &str,
) -> Result<(), String> {
    let dir = host.p(sys::RECORDS);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = record_path(host, inst);
    // how the runner starts and its version (host/listener.rs) stay as recorded
    let old: serde_json::Value = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(serde_json::Value::Null);
    let mut v = serde_json::json!({ "instance": inst, "url": url, "runner_name": runner_name, "labels": labels, "host_labels": host_labels });
    for k in ["start", "runner_version"] {
        if let (Some(x), Some(o)) = (old.get(k), v.as_object_mut()) {
            o.insert(k.into(), x.clone());
        }
    }
    fs::write(&path, format!("{v:#}\n"))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The host's labels a runner was registered with (its record's host_labels); None for a record
/// from before 0.21, which does not say.
pub fn host_labels_of(host: &Host, inst: &str) -> Option<String> {
    let t = fs::read_to_string(record_path(host, inst)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&t).ok()?;
    v.get("host_labels")?.as_str().map(String::from)
}

/// Before the host's labels change: each record that does not say which labels its runner was
/// registered with gets `old`, the labels until now, so that `add` can tell it from the new ones.
pub fn note_host_labels(host: &Host, old: &str) {
    let Ok(rd) = fs::read_dir(host.p(sys::RECORDS)) else {
        return;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(mut v) = fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        else {
            continue;
        };
        if let Some(o) = v.as_object_mut()
            && !o.contains_key("host_labels")
        {
            o.insert("host_labels".into(), old.into());
            let _ = fs::write(&path, format!("{v:#}\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_says_which_labels_of_the_host_its_runner_has() {
        let root = std::env::temp_dir().join(format!("runyard-labels-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let host = Host::new(Some(root.clone()));
        let dir = host.p(sys::RECORDS);
        fs::create_dir_all(&dir).unwrap_or_default();
        // a record of before 0.21 says nothing; before the labels change it gets the old ones
        let old = dir.join("acme.x.1.json");
        fs::write(&old, "{\"instance\": \"acme.x.1\", \"labels\": \"\"}\n").unwrap_or_default();
        write_record(
            &host,
            "acme.x.2",
            "https://github.com/acme/x",
            "h-2",
            "",
            "gpu",
        )
        .unwrap_or_default();
        assert_eq!(host_labels_of(&host, "acme.x.1"), None);
        note_host_labels(&host, "lab");
        assert_eq!(host_labels_of(&host, "acme.x.1").as_deref(), Some("lab"));
        // one that says already keeps what it says
        assert_eq!(host_labels_of(&host, "acme.x.2").as_deref(), Some("gpu"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unit_names() {
        assert!(valid_unit("actions.runner.o-r.host-a-paper.service"));
        assert!(valid_unit("actions.runner.lab-paper.service"));
        assert!(!valid_unit("/srv/runyard/x/evil.service"));
        assert!(!valid_unit("actions.runner.../../x.service"));
        assert!(!valid_unit("actions.runner.a/b.service"));
        assert!(!valid_unit("actions.runner..service"));
        assert!(!valid_unit("actions.runner.a b.service"));
    }

    #[test]
    fn runner_file_with_bom() {
        let t = "\u{feff}{\"agentId\": 3, \"agentName\": \"host-a-paper\", \"gitHubUrl\": \"https://github.com/o/r\", \"workFolder\": \"/w\"}";
        let r = parse_runner_file(t).unwrap();
        assert_eq!(r.url, "https://github.com/o/r");
        assert_eq!(r.runner_name, "host-a-paper");
        assert!(parse_runner_file("{}").is_err());
        assert!(parse_runner_file("nope").is_err());
    }

    #[test]
    fn job_log() {
        let log = "\
√ Connected to GitHub
2026-12-11 08:00:00Z: Listening for Jobs
2026-12-11 08:00:01Z: Running job: test (1)
2026-12-11 08:05:00Z: Job test (1) completed with result: Succeeded
2026-12-11 08:06:00Z: Running job: test (2)
2026-12-11 08:09:00Z: Job test (2) completed with result: Failed
2026-12-11 08:10:00Z: Running job: aggregate
";
        let j = parse_jobs(log);
        assert_eq!(j.len(), 3);
        assert_eq!(j[0].result.as_deref(), Some("Succeeded"));
        assert_eq!(j[1].result.as_deref(), Some("Failed"));
        assert_eq!(j[1].finished.as_deref(), Some("2026-12-11 08:09:00Z"));
        assert_eq!(j[2].name, "aggregate");
        assert_eq!(j[2].result, None);
    }

    #[test]
    fn rejection_detection() {
        let bad = "t: Connected to GitHub\nFailed to create a session. The runner registration has been deleted from the server, please re-configure.\n";
        assert!(rejected_in_log(bad));
        let later_ok = format!("{bad}t2: Listening for Jobs\n");
        assert!(!rejected_in_log(&later_ok));
        assert!(!rejected_in_log("t: Listening for Jobs\n"));
    }

    #[test]
    fn completion_without_start() {
        let j = parse_jobs("2026-12-11 08:05:00Z: Job x completed with result: Canceled\n");
        assert_eq!(j.len(), 1);
        assert_eq!(j[0].started, "?");
    }
}
