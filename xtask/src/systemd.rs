//! `cargo xtask systemd-test`: runyard against the real systemd of the runner hosts (Ubuntu
//! 26.04, systemd 259) in a Docker container with systemd as PID 1. Stand-in runner units
//! (`sleep infinity` as their own users) take the place of GitHub's runner, and a stand-in GitHub
//! API served from here answers runyard-scout. What this covers and what it does not is listed in
//! docs/development.md.
//!
//! Needs Docker with privileged containers. The image is built from tests/systemd/Dockerfile.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IMAGE: &str = "runyard-systemd-test";
pub const NAME: &str = "runyard-systemd-test";

pub type R<T> = Result<T, String>;

/// The stand-in GitHub: queued jobs per owner/repo, and an answer to force (401, 403, ...).
#[derive(Default)]
struct Mock {
    queued: BTreeMap<String, u32>,
    force_status: Option<u16>,
    /// runyard's runner group of the organization lets every repository use the runners
    group_open: bool,
    requests: u32,
    with_token: u32,
    /// answers "304 Not Modified" (to a request with the ETag of the answer it would get)
    not_modified: u32,
    /// github-authentication-token-expiration, sent with every answer when set
    expires: Option<String>,
    /// repositories GitHub says are public (the rest are private)
    public: std::collections::BTreeSet<String>,
}

/// GitHub's form of a time `days` from now: "YYYY-MM-DD HH:MM:SS UTC".
fn github_time(days: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
        + days * 86400;
    let (z, secs) = (now.div_euclid(86400) + 719468, now.rem_euclid(86400));
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

fn answer(m: &mut Mock, path: &str, auth: bool) -> (u16, String) {
    m.requests += 1;
    if auth {
        m.with_token += 1;
    }
    if let Some(s) = m.force_status {
        return (s, r#"{"message":"Bad credentials"}"#.into());
    }
    if !auth {
        return (401, r#"{"message":"Requires authentication"}"#.into());
    }
    let parts: Vec<&str> = path.split('?').collect();
    let route = parts.first().copied().unwrap_or("");
    let query = parts.get(1).copied().unwrap_or("");
    let seg: Vec<&str> = route.trim_start_matches('/').split('/').collect();
    match seg.as_slice() {
        ["user", "repos"] => {
            let names: Vec<&str> = GROUPS
                .iter()
                .map(|(_, r, _)| *r)
                .chain([UNSERVED, "acme/archived"])
                .collect();
            let list: Vec<String> = if query.contains("page=1") {
                names
                    .iter()
                    .map(|full| {
                        let (o, n) = full.split_once('/').unwrap_or(("", full));
                        format!(
                            r#"{{"name": "{n}", "full_name": "{full}", "owner": {{"login": "{o}"}}, "private": true, "archived": {}}}"#,
                            n == "archived"
                        )
                    })
                    .collect()
            } else {
                vec![]
            };
            (200, format!("[{}]", list.join(",")))
        }
        ["orgs", o, "actions", "runner-groups"] if *o == ORG => (
            200,
            format!(
                r#"{{"runner_groups": [{{"id": 1, "name": "Default", "visibility": "all"}}, {{"id": 7, "name": "runyard", "visibility": "{}", "allows_public_repositories": {}}}]}}"#,
                if m.group_open { "all" } else { "selected" },
                m.group_open
            ),
        ),
        ["orgs", o, "actions", "runner-groups", "7", "repositories"] if *o == ORG => (
            200,
            format!(r#"{{"repositories": [{{"name": "{ORG_REPO}", "private": true}}]}}"#),
        ),
        ["repos", o, r] => {
            let public = m.public.contains(&format!("{o}/{r}"));
            (
                200,
                format!(
                    r#"{{"full_name": "{o}/{r}", "private": {}, "visibility": "{}"}}"#,
                    !public,
                    if public { "public" } else { "private" }
                ),
            )
        }
        ["repos", o, r, "actions", "runs"] => {
            let repo = format!("{o}/{r}");
            let n = m.queued.get(&repo).copied().unwrap_or(0);
            let runs = if query.contains("status=queued") && n > 0 {
                r#"[{"id": 1}]"#
            } else {
                "[]"
            };
            (
                200,
                format!(r#"{{"total_count": 0, "workflow_runs": {runs}}}"#),
            )
        }
        ["repos", o, r, "actions", "runs", _, "jobs"] => {
            let repo = format!("{o}/{r}");
            let n = m.queued.get(&repo).copied().unwrap_or(0);
            let jobs: Vec<String> = (0..n)
                .map(|i| format!(r#"{{"id": {i}, "status": "queued", "name": "job {i}", "labels": ["self-hosted", "Linux", "X64", "runyard"], "created_at": "2026-01-01T00:00:00Z"}}"#))
                .collect();
            (200, format!(r#"{{"jobs": [{}]}}"#, jobs.join(",")))
        }
        _ => (404, r#"{"message":"Not Found"}"#.into()),
    }
}

/// A weak ETag of an answer, in GitHub's form: of its body, and of the token's expiry. The
/// stand-in knows one token, and the test changes that token's expiry where a person would set
/// another token; runyard-scout asks in full again with another token, so here the answers to
/// "another token" get another ETag.
fn etag(body: &str, expires: Option<&str>) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut h);
    expires.hash(&mut h);
    format!("W/\"{:016x}\"", h.finish())
}

fn serve(mock: Arc<Mutex<Mock>>) -> R<u16> {
    let l = TcpListener::bind("0.0.0.0:0").map_err(|e| format!("mock: {e}"))?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(&s);
            let mut first = String::new();
            if r.read_line(&mut first).is_err() {
                continue;
            }
            let mut auth = false;
            let mut condition = None;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                let lower = h.to_ascii_lowercase();
                if lower.starts_with("authorization: bearer github_pat_") {
                    auth = true;
                }
                if lower.starts_with("if-none-match:") {
                    condition = h.split_once(':').map(|x| x.1.trim().to_string());
                }
            }
            let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
            // As GitHub: an ETag of the body with every 200, and to a request that names that
            // ETag (If-None-Match) a 304 without a body. The rate limit's headers say plenty is
            // left, so the pace of runyard-scout's looks stays the one the test sets.
            let (code, body, expires, tag) = match mock.lock() {
                Ok(mut m) => {
                    let (c, b) = answer(&mut m, &path, auth);
                    let tag = etag(&b, m.expires.as_deref());
                    let same = c == 200 && condition.as_deref() == Some(tag.as_str());
                    if same {
                        m.not_modified += 1;
                    }
                    (if same { 304 } else { c }, b, m.expires.clone(), tag)
                }
                Err(_) => (500, "{}".into(), None, String::new()),
            };
            let expires = expires
                .map(|e| format!("github-authentication-token-expiration: {e}\r\n"))
                .unwrap_or_default();
            let rate = "x-ratelimit-limit: 5000\r\nx-ratelimit-remaining: 4900\r\nx-ratelimit-reset: 4102444800\r\n";
            let mut w = &s;
            let _ = match code {
                304 => write!(
                    w,
                    "HTTP/1.1 304 X\r\netag: {tag}\r\n{expires}{rate}Connection: close\r\n\r\n"
                ),
                200 => write!(
                    w,
                    "HTTP/1.1 200 X\r\nContent-Type: application/json\r\netag: {tag}\r\n{expires}{rate}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
                _ => write!(
                    w,
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\n{expires}{rate}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            };
        }
    });
    Ok(port)
}

pub fn docker(args: &[&str]) -> R<(bool, String)> {
    let o = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run docker: {e}"))?;
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    Ok((o.status.success(), s))
}

/// Run a command in the container (as root).
pub fn sh(cmd: &str) -> R<(bool, String)> {
    if coverage().is_some() {
        let env = format!("LLVM_PROFILE_FILE={PROFILE}");
        return docker(&["exec", "-e", &env, NAME, "bash", "-c", cmd]);
    }
    docker(&["exec", NAME, "bash", "-c", cmd])
}

/// Under `cargo llvm-cov` (its environment from `cargo llvm-cov show-env`): where it reads the
/// profiles of what ran. The lines this test runs in the container count there too.
fn coverage() -> Option<PathBuf> {
    if std::env::var_os("CARGO_LLVM_COV").is_none_or(|v| v != "1") {
        return None;
    }
    std::env::var_os("CARGO_LLVM_COV_TARGET_DIR").map(PathBuf::from)
}

/// Where each runyard process in the container writes the lines it runs (%c: as they run). Not
/// under a name that begins with "runyard": such a name is runyard's own, and doctor reports one
/// that its records do not account for, as it would on a host.
const PROFILE: &str = "/var/lib/llvm-cov/runyard-systemd-%p%c.profraw";

/// Every process of the container, units included, writes its profile. runyard-scout sees the
/// file system read-only: it alone is given the directory. Not every unit: ReadWritePaths= gives a
/// unit a mount namespace of its own, and the network namespace that runyard-netns@ mounts would
/// then stay inside it, out of the runners' sight.
fn count_lines_run() -> R<()> {
    must(&format!(
        "install -d -m 1777 /var/lib/llvm-cov && systemctl set-environment LLVM_PROFILE_FILE={PROFILE} \
         && install -d /etc/systemd/system/runyard-scout.service.d \
         && printf '[Service]\\nReadWritePaths=-/var/lib/llvm-cov\\n' > /etc/systemd/system/runyard-scout.service.d/llvm-cov.conf \
         && systemctl daemon-reload"
    ))?;
    Ok(())
}

/// The profiles, next to those of `cargo test`, for `cargo llvm-cov report`.
fn collect_lines_run(dir: &Path) -> R<()> {
    let (ok, out) = docker(&[
        "cp",
        &format!("{NAME}:/var/lib/llvm-cov/."),
        &dir.to_string_lossy(),
    ])?;
    if !ok {
        return Err(format!("docker cp of the profiles: {out}"));
    }
    Ok(())
}

pub fn must(cmd: &str) -> R<String> {
    let (ok, out) = sh(cmd)?;
    if ok {
        Ok(out)
    } else {
        Err(format!("in the container: {cmd}\n{out}"))
    }
}

fn wait_for(what: &str, secs: u64, f: &mut dyn FnMut() -> R<bool>) -> R<()> {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // what the seats' decisions and the units say: a failure on a CI runner cannot be looked at later
    let (_, seen) = sh(
        "runyard status 2>&1; systemctl list-units 'runyard-*' --plain --no-legend --all; journalctl -u runyard-master.service -u runyard-scout.service -u runyard-observe.service -n 60 -o short-precise --no-pager",
    )?;
    Err(format!(
        "timed out after {secs} s waiting until {what}. The host then:\n{seen}"
    ))
}

/// Units that hold a seat and run (`active`), by name.
fn running() -> R<Vec<String>> {
    let out = must("systemctl list-units 'runyard-runner@*' --plain --no-legend --all")?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.get(2) == Some(&"active") && w.get(3) == Some(&"running"))
                .then(|| w.first().map(|s| s.to_string()))
                .flatten()
        })
        .collect())
}

/// The repository of a stand-in runner: alpha for runyard-runner@acme.alpha.1.service.
fn group_of(unit: &str) -> &str {
    unit.trim_start_matches("runyard-runner@acme.")
        .split('.')
        .next()
        .unwrap_or("")
}

/// The user a runner unit runs as.
fn user_of(unit: &str) -> R<String> {
    Ok(must(&format!("systemctl show -p User --value {unit}"))?
        .trim()
        .to_string())
}

struct Check {
    passed: Vec<String>,
    /// what this container cannot show, said aloud and never counted as passed
    unverified: Vec<String>,
    /// whether the kernel here applies systemd's IP access lists to a unit's sockets
    enforced: bool,
}

impl Check {
    fn ok(&mut self, what: &str) {
        println!("  ok  {what}");
        self.passed.push(what.to_string());
    }
    fn not_here(&mut self, what: &str) {
        println!("  --  NOT VERIFIED HERE: {what}");
        self.unverified.push(what.to_string());
    }
}

const NO_IP_LISTS: &str = "this kernel does not apply systemd's IP access lists to the container's units (no cgroup BPF socket filter here); verify on a real host";

pub fn run(root: &Path, keep: bool) -> R<i32> {
    let bin = build(root)?;
    let mock = Arc::new(Mutex::new(Mock::default()));
    let port = serve(mock.clone())?;
    start_container(root)?;
    if coverage().is_some() {
        count_lines_run()?;
    }
    let r = scenario(&bin, port, &mock).and_then(|mut c| {
        prebuilt(&mut c, root)?;
        Ok(c)
    });
    if let Some(dir) = coverage() {
        collect_lines_run(&dir)?;
    }
    if keep {
        println!("xtask: container {NAME} kept (docker rm -f {NAME})");
    } else {
        let _ = docker(&["rm", "-f", NAME]);
    }
    let c = r?;
    println!("systemd-test: {} checks passed", c.passed.len());
    if !c.unverified.is_empty() {
        println!(
            "systemd-test: {} checks could not be made in this container:",
            c.unverified.len()
        );
        for u in &c.unverified {
            println!("  - {u}");
        }
    }
    Ok(0)
}

pub fn build(root: &Path) -> R<PathBuf> {
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--quiet", "--bin", "runyard"])
        .current_dir(root);
    // the tests publish this build as the development build of its commit (as dev.yml would), so
    // it says so: a host checks that the program is the development build it was sent
    cmd.env("RUNYARD_DEV_BUILD", "1");
    if coverage().is_some() {
        // the counters live in the profile file as they change: the daemons of the test end
        // with the container, killed, and their lines run still count
        cmd.env("RUSTFLAGS", "-Cllvm-args=-runtime-counter-relocation");
    }
    let st = cmd.status().map_err(|e| format!("cargo: {e}"))?;
    if !st.success() {
        return Err("cargo build failed".into());
    }
    Ok(root.join("target/debug/runyard"))
}

pub fn start_container(root: &Path) -> R<()> {
    let (ok, out) = docker(&[
        "build",
        "-q",
        "-t",
        IMAGE,
        &root.join("tests/systemd").to_string_lossy(),
    ])?;
    if !ok {
        return Err(format!("docker build: {out}"));
    }
    let _ = docker(&["rm", "-f", NAME]);
    // systemd needs a cgroup2 tree of its own. On a host with the hybrid (v1) layout, give it a
    // directory of the unified hierarchy; on a cgroup2 host a private namespace does.
    let unified = Path::new("/sys/fs/cgroup/unified");
    let mut args: Vec<String> = ["run", "-d", "--name", NAME, "--privileged"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if unified.is_dir() {
        let d = unified.join(NAME);
        std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        args.extend([
            "--cgroupns=host".into(),
            "-v".into(),
            format!("{}:/sys/fs/cgroup:rw", d.display()),
        ]);
    } else {
        args.push("--cgroupns=private".into());
    }
    args.extend(
        ["--tmpfs", "/run", "--tmpfs", "/run/lock", IMAGE]
            .iter()
            .map(|s| s.to_string()),
    );
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let (ok, out) = docker(&a)?;
    if !ok {
        return Err(format!("docker run: {out}"));
    }
    wait_for("systemd is up", 60, &mut || {
        let (_, out) = sh("systemctl is-system-running")?;
        Ok(["running", "degraded"].contains(&out.trim()))
    })?;
    // A network that inspects TLS (a company proxy) signs with its own authority; the container
    // trusts the same certificates as this machine (SSL_CERT_FILE), so that runyard's check of
    // the clock against GitHub works in it as on a host.
    if let Some(ca) = std::env::var_os("SSL_CERT_FILE").filter(|f| Path::new(f).is_file()) {
        let (ok, out) = docker(&[
            "cp",
            &ca.to_string_lossy(),
            &format!("{NAME}:/usr/local/share/ca-certificates/runyard-test.crt"),
        ])?;
        if !ok {
            return Err(format!("docker cp of SSL_CERT_FILE: {out}"));
        }
        must("update-ca-certificates >/dev/null 2>&1")?;
    }
    Ok(())
}

fn gateway() -> R<String> {
    let (ok, out) = docker(&[
        "inspect",
        "-f",
        "{{range .NetworkSettings.Networks}}{{.Gateway}}{{end}}",
        NAME,
    ])?;
    let g = out.trim().to_string();
    if ok && !g.is_empty() {
        Ok(g)
    } else {
        Err(format!("no gateway for the container: {out}"))
    }
}

/// An organization served as a whole, and the repository its runner group selects.
const ORG: &str = "lab-org";
const ORG_REPO: &str = "model";

/// A private repository of the token's owner with no runner on the host.
const UNSERVED: &str = "acme/delta";

const GROUPS: &[(&str, &str, u32)] = &[
    ("alpha", "acme/alpha", 2),
    ("beta", "acme/beta", 2),
    ("gamma", "acme/gamma", 1),
];

fn scenario(bin: &Path, port: u16, mock: &Arc<Mutex<Mock>>) -> R<Check> {
    let mut c = Check {
        passed: vec![],
        unverified: vec![],
        enforced: true,
    };
    let (ok, out) = docker(&[
        "cp",
        &bin.to_string_lossy(),
        &format!("{NAME}:/root/runyard"),
    ])?;
    if !ok {
        return Err(format!("docker cp: {out}"));
    }
    let gw = gateway()?;
    // a release, as the update installs it
    let id = must("cd /root && ./runyard host release stage 0000000 | tail -1")?;
    let id = id.trim().rsplit(' ').next().unwrap_or("").to_string();
    must(
        "mkdir -p /etc/runyard/instances && printf 'RUNYARD_MAX_CONCURRENT_JOBS=2\\nRUNYARD_JOB_NETWORK=shared\\nRUNYARD_ROOT=/srv/runyard\\nRUNYARD_MIN_FREE_GIB=1\\n' > /etc/runyard/runyard.conf",
    )?;
    let mut units = vec![];
    for (g, repo, n) in GROUPS {
        for i in 1..=*n {
            // a runner of the template whose listener is a stand-in (no GitHub)
            let inst = format!("acme.{g}.{i}");
            must(&format!(
                "mkdir -p /srv/runyard/{inst}/actions-runner && printf 'ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh\\nACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh\\n' > /srv/runyard/{inst}/actions-runner/.env && printf '{{\"agentName\": \"stand-in-{g}-{i}\", \"gitHubUrl\": \"https://github.com/{repo}\"}}' > /srv/runyard/{inst}/actions-runner/.runner && printf '{{\"url\": \"https://github.com/{repo}\", \"labels\": \"\"}}\\n' > /etc/runyard/instances/{inst}.json"
            ))?;
            // its stdout is the unit's name; a note on stderr (such as the built-in unit file
            // being used) is not part of it
            let unit = must(&format!(
                "/root/runyard host unit install {inst} 2>/dev/null"
            ))?
            .trim()
            .to_string();
            let user = must(&format!(
                "sed -n 's/^User=//p' /etc/systemd/system/{unit}.d/instance.conf"
            ))?;
            must(&format!(
                // the runner's user owns its home, as `runyard add` makes it
                "useradd -M -d /srv/runyard/{inst} -s /usr/sbin/nologin {u} && chown -R {u}: /srv/runyard/{inst} && chmod 750 /srv/runyard/{inst} && printf '[Service]\\nExecStart=\\nExecStart=/bin/sleep infinity\\nRestart=no\\n' > /etc/systemd/system/{unit}.d/zz-stand-in.conf && systemctl enable -q {unit}",
                u = user.trim()
            ))?;
            units.push(unit);
        }
    }
    must(&format!("/root/runyard host release switch {id}"))?;
    // the maintenance timers stay off: the test runs each job itself, when the scenario needs it.
    // In a container OnBootSec counts from the host's boot, so a timer the release enabled fires
    // within its random delay, and runner-update then swapped a runner under a later check.
    must(
        "for t in $(systemctl list-unit-files 'runyard-*.timer' --no-legend | cut -d' ' -f1); do systemctl stop $t; systemctl disable -q $t 2>/dev/null; done; true",
    )?;
    // the clock check before the runners' first start: in a container NTP never syncs, so it
    // falls back to GitHub's time after 30 s, which every runner start would wait for
    must(
        "mkdir -p /etc/systemd/system/runyard-clock-boot.service.d && printf '[Service]\\nExecStart=\\nExecStart=/bin/true\\n' > /etc/systemd/system/runyard-clock-boot.service.d/zz-test.conf && systemctl daemon-reload",
    )?;
    let template = must("cat /etc/systemd/system/runyard-runner@.service")?;
    if !template.contains("ExecCondition=+/opt/runyard/current/bin/runyard host seat-check %n") {
        return Err(format!(
            "the release did not install the runner template with its seat check: {template}"
        ));
    }
    c.ok("the release installs the runner template, with the seat check");
    // before an update changes anything, the new version says whether it can take the host
    // over: a setting it would not take stops it, with the line, and changes nothing
    let (ok, out) = sh("/root/runyard host check-upgrade")?;
    if !ok || !out.contains("the update may go on") {
        return Err(format!(
            "check-upgrade refused a host it can take over:\n{out}"
        ));
    }
    must(
        "cp /etc/runyard/runyard.conf /root/conf.before && echo RUNYARD_FOLLOW=nightly >> /etc/runyard/runyard.conf",
    )?;
    let (ok, out) = sh("/root/runyard host check-upgrade --from 0.21.0; echo rc=$?")?;
    let after = must("cat /etc/runyard/runyard.conf")?;
    if !ok
        || !out.contains("rc=3")
        || !out.contains("line 5: RUNYARD_FOLLOW = nightly")
        || !after.contains("RUNYARD_FOLLOW=nightly")
    {
        return Err(format!(
            "check-upgrade did not stop at a setting the new version does not take:\n{out}"
        ));
    }
    must("mv /root/conf.before /etc/runyard/runyard.conf")?;
    c.ok("an update is checked against the host before it changes anything: a setting the new version does not take stops it, named by its line (host check-upgrade)");
    // `host install --detach` (how sync installs a build) runs this program in the unit
    // runyard-install; a build that is not there stops it before anything changes
    must("mkdir -p /root/incoming-empty")?;
    let (ok, out) = sh(&format!(
        "/root/runyard host install dev@{} --from /root/incoming-empty --detach; echo rc=$?",
        "0".repeat(40)
    ))?;
    let unit = must("journalctl -u runyard-install -o cat --no-pager || true")?;
    if !ok
        || out.contains("rc=0")
        || out.contains("couldn't get address")
        || unit.contains("couldn't get address")
        || !out.contains("nothing was changed")
    {
        return Err(format!(
            "host install --detach did not run runyard in its unit:\n{out}\n{unit}"
        ));
    }
    c.ok("host install --detach runs runyard in the unit runyard-install; a build that is not there changes nothing");
    // the same as events, for the machine that runs sync: every line an event, the last a fail
    let (_, out) = sh(&format!(
        "/root/runyard host install dev@{} --from /root/incoming-empty --detach --events",
        "0".repeat(40)
    ))?;
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty()
        || !lines.iter().all(|l| l.starts_with("{\"event\":"))
        || !lines
            .last()
            .is_some_and(|l| l.starts_with("{\"event\":\"fail\"") && l.contains("not installed"))
    {
        return Err(format!(
            "host install --detach --events did not say it as events:\n{out}"
        ));
    }
    c.ok("host install --detach --events says the install as events: its lines as output, then how it ended");
    // an address of the LAN to keep jobs from (192.168.77.1) and one that stands for the internet
    // (198.51.100.1), both on lo (this kernel may lack dummy interfaces); the container's own
    // subnet on eth0 is the directly connected one
    must("ip addr add 192.168.77.1/32 dev lo && ip addr add 198.51.100.1/32 dev lo")?;
    let (ok, out) = sh("/root/runyard host network-check")?;
    let lists = must("cat /etc/systemd/system/runyard-runner@.service.d/network.conf")?;
    if !lists.contains("192.168.0.0/16") || !lists.contains("IPAddressAllow=127.0.0.0/8") {
        return Err(format!(
            "the network check did not write the lists:\n{out}\n{lists}"
        ));
    }
    c.ok("the network check writes what jobs may reach to every runner unit");
    if ok {
        c.ok("the network check tries the lists out in a unit of its own (the LAN refused, localhost reachable)");
    } else if out.contains("NOT DENIED") {
        // the kernel here lets the denied address through: what must hold then is that no
        // runner goes online, with the reason in words
        c.enforced = false;
        let state = must("cat /run/runyard-seats/network")?;
        let (took, said) = sh("/root/runyard host seat-check runyard-runner@acme.alpha.1.service")?;
        if !state.starts_with("fail") || took || !said.contains("network:") {
            return Err(format!(
                "a network check that failed did not keep runners offline:\n{out}\nstate: {state}\nseat-check: {said}"
            ));
        }
        c.ok("when the lists do not hold, the check fails with what got through, and no runner takes a seat (fail closed)");
        c.not_here(&format!("jobs are refused the LAN: {NO_IP_LISTS}"));
        // the rest of the scenario is about seats, not the network: say the lists hold
        must("echo ok > /run/runyard-seats/network")?;
    } else {
        return Err(format!("the network check did not pass:\n{out}\n{lists}"));
    }
    // a failure left by an older release (as after an update): runyard-probe, once started,
    // must not keep it for its 10 minutes
    if c.enforced {
        must("echo 'fail left by an older release' > /run/runyard-seats/network")?;
    }
    // runyard-master and runyard-observe, from the test build; runyard-scout and runyard-probe
    // are the real units with a drop-in that runs the test build (scout talks to the stand-in
    // GitHub), so that scout runs as the user systemd makes for it, with the tokens as credentials
    // (the test build in a place that user can read, and outside /usr and /opt: test mode)
    let unit = |exec: &str, env: &str| {
        format!(
            "[Service]\\nType=notify\\nNotifyAccess=main\\nWatchdogSec=15s\\nRestart=always\\nRestartSec=1\\nExecStart=/root/runyard host {exec}\\nEnvironment=RUNYARD_TESTING=1 {env}\\n"
        )
    };
    let real = |name: &str, text: &str, dropin: &str| {
        let file = format!("cat > /etc/systemd/system/{name} <<'EOF'\n{text}EOF\n");
        if dropin.is_empty() {
            return file;
        }
        format!(
            "{file}mkdir -p /etc/systemd/system/{name}.d && cat > /etc/systemd/system/{name}.d/zz-test.conf <<'EOF'\n[Unit]\nConditionPathExists=\n[Service]\nExecStart=\n{dropin}EOF\n"
        )
    };
    let netcheck_env = if c.enforced {
        ""
    } else {
        // where the lists do not hold, the state was set by hand above: keep runyard-probe
        // from checking again during the test
        " RUNYARD_NETWORK_POLL=86400"
    };
    must(&format!(
        "install -D -m 755 /root/runyard /var/lib/runyard-test/runyard && {}{}{}printf '{}' > /etc/systemd/system/runyard-master.service && printf '{}' > /etc/systemd/system/runyard-observe.service && mkdir -p /etc/runyard/tokens && chmod 700 /etc/runyard/tokens && (umask 077; printf 'github_pat_%070d\\n' 7 > /etc/runyard/tokens/acme) && systemctl daemon-reload && systemctl start runyard-probe.timer runyard-scout.service runyard-observe.service runyard-master.service",
        real(
            "runyard-scout.service",
            include_str!("../../host/systemd/runyard-scout.service"),
            &format!(
                "ExecStart=/var/lib/runyard-test/runyard host scout\nWatchdogSec=15s\nRestartSec=1\nEnvironment=RUNYARD_TESTING=1 RUNYARD_GITHUB_API=http://{gw}:{port} RUNYARD_DEMAND_POLL=3 RUNYARD_PUBLIC_POLL=3 RUNYARD_UNSERVED_POLL=5 RUNYARD_GROUP_POLL=3\n"
            ),
        ),
        real(
            "runyard-probe.service",
            include_str!("../../host/systemd/runyard-probe.service"),
            &format!(
                "ExecStart=/root/runyard host network-check --when-due\nEnvironment=RUNYARD_TESTING=1 RUNYARD_NETCHECK_CONNECT=none{netcheck_env}\n"
            ),
        ),
        real(
            "runyard-probe.timer",
            include_str!("../../host/systemd/runyard-probe.timer"),
            "",
        ),
        unit("master", "RUNYARD_SEAT_DWELL=5"),
        unit("observe", ""),
    ))?;
    if c.enforced {
        wait_for("runyard-probe checks the network again", 30, &mut || {
            Ok(must("cat /run/runyard-seats/network")?.starts_with("ok"))
        })?;
        c.ok("runyard-probe (root, every minute) checks again at once when the last check failed (a failure an older release left does not keep runners offline for 10 minutes)");
    }
    // runyard-scout runs as a user of its own, not root, with no capabilities, and writes only
    // its own directory
    wait_for("runyard-scout runs", 20, &mut || {
        Ok(sh("systemctl is-active -q runyard-scout.service")?.0)
    })?;
    let who = must(
        "pid=$(systemctl show -p MainPID --value runyard-scout.service); stat -c '%u' /proc/$pid; grep -E '^Cap(Eff|Prm|Bnd):' /proc/$pid/status; stat -c '%U %a' /run/runyard-scout/out",
    )?;
    let mut lines = who.lines();
    let uid: u32 = lines.next().unwrap_or("0").trim().parse().unwrap_or(0);
    let caps_empty = who.lines().filter(|l| l.starts_with("Cap")).all(|l| {
        l.split_whitespace()
            .nth(1)
            .is_some_and(|v| v.trim_start_matches('0').is_empty())
    });
    if uid == 0 || !caps_empty || !who.contains(" 755") {
        return Err(format!(
            "runyard-scout does not run as a user of its own without capabilities:\n{who}"
        ));
    }
    c.ok("runyard-scout runs as a user systemd makes for it (DynamicUser), with no capabilities, and writes only /run/runyard-scout/out");
    // the directory above it is root's and stays the same one when runyard-scout starts again
    // (systemd makes only `out` anew): the runners' units hide that one from their jobs, which
    // holds only for a directory that is not made anew
    let place = || must("stat -c '%U %a %i' /run/runyard-scout");
    let before = place()?;
    must("systemctl restart runyard-scout.service")?;
    wait_for("runyard-scout runs again", 20, &mut || {
        Ok(sh("systemctl is-active -q runyard-scout.service && test -d /run/runyard-scout/out")?.0)
    })?;
    let after = place()?;
    if !before.starts_with("root 755 ") || before != after {
        return Err(format!(
            "/run/runyard-scout is not root's, or was made anew when runyard-scout started again: before {} after {}",
            before.trim(),
            after.trim()
        ));
    }
    c.ok("/run/runyard-scout is root's and stays in place when runyard-scout starts again; only its out directory is made anew");
    // runyard-observe writes what it sees for runyard-master, with the time
    wait_for("runyard-observe writes its look", 20, &mut || {
        Ok(
            must("cat /run/runyard-seats/observation.json 2>/dev/null || true")?
                .contains("\"at\":"),
        )
    })?;
    c.ok("runyard-observe writes its look at the runners and the host for runyard-master (observation.json)");
    // Type=notify and the watchdog: it said it is ready and pings; stuck (SIGSTOP), it is
    // stopped and started again by systemd without anyone looking
    wait_for("runyard-master pings the watchdog", 20, &mut || {
        Ok(
            must("systemctl show -p WatchdogTimestampMonotonic --value runyard-master.service")?
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
                > 0,
        )
    })?;
    let restarts = || -> R<u64> {
        Ok(
            must("systemctl show -p NRestarts --value runyard-master.service")?
                .trim()
                .parse()
                .unwrap_or(0),
        )
    };
    let before = restarts()?;
    must("kill -STOP $(systemctl show -p MainPID --value runyard-master.service)")?;
    wait_for("systemd restarts a stuck runyard-master", 60, &mut || {
        Ok(restarts()? > before
            && must("systemctl is-active runyard-master.service || true")?.trim() == "active")
    })?;
    let log = must("journalctl -u runyard-master.service -o cat --no-pager")?;
    if !log.contains("Watchdog timeout") {
        return Err(format!(
            "runyard-master was restarted, but not by its watchdog:\n{log}"
        ));
    }
    c.ok("runyard-master says when it is ready and pings systemd's watchdog; stuck, it is stopped and started again (WatchdogSec)");
    must(&format!("systemctl --no-block start {}", units.join(" ")))?;
    wait_for(
        "2 runners hold seats",
        30,
        &mut || Ok(running()?.len() == 2),
    )?;
    // the others: on standby, their start skipped by the ExecCondition (no failure, no restarts,
    // no process waiting)
    std::thread::sleep(Duration::from_secs(3));
    for u in &units {
        if running()?.contains(u) {
            continue;
        }
        let st = must(&format!(
            "systemctl show -p ActiveState -p Result -p NRestarts {u}; ls /run/runyard-seats/wait.{u}"
        ))?;
        // exec-condition: systemd skipped the start (not a failure, no restart)
        for line in [
            "ActiveState=inactive",
            "Result=exec-condition",
            "NRestarts=0",
        ] {
            if !st.lines().any(|l| l == line) {
                return Err(format!("{u} is not on standby as expected ({line}):\n{st}"));
            }
        }
    }
    let (_, waiting) = sh("pgrep -fc 'runyard host seat'")?;
    if waiting.trim() != "0" {
        return Err(format!(
            "{} seat processes wait; none should",
            waiting.trim()
        ));
    }
    c.ok("2 of 5 runners online with a limit of 2; the other 3 are on standby: their start skipped without a failure, no restart, no process waiting");
    // a listener that ends after its job (run --once) is started again by systemd and keeps its
    // seat: a job GitHub handed it meanwhile waits for this runner, not for another one (the
    // stand-in units have no Restart=, so the restart is asked for here: the same seat-check)
    let first = running()?
        .first()
        .cloned()
        .ok_or("no runner online to end")?;
    must(&format!("systemctl restart {first}"))?;
    wait_for("the runner that ended is online again", 30, &mut || {
        Ok(running()?.contains(&first))
    })?;
    let said = must(&format!("journalctl -u {first} -o cat --no-pager"))?;
    if !said.contains("keeps its seat") || running()?.len() != 2 {
        return Err(format!(
            "{first} did not keep its seat when started again:\n{said}\nonline: {:?}",
            running()?
        ));
    }
    c.ok("a runner whose listener ended (one job per start) is started again and keeps its seat");
    for u in running()? {
        let cg = must(&format!("systemctl show -p ControlGroup --value {u}"))?;
        let want = format!("/runyard.slice/runyard-acme_{}.slice/{u}", group_of(&u));
        if !cg.trim().ends_with(&want) {
            return Err(format!("{u} runs in {} instead of {want}", cg.trim()));
        }
    }
    c.ok("each runner runs in its repository's slice under runyard.slice");
    // memory is shared with a share per seat, set when a runner takes its seat (share.rs)
    let total: u64 = must("awk '/^MemTotal:/ {print $2}' /proc/meminfo")?
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("MemTotal: {e}"))?
        * 1024;
    let gib = 1024 * 1024 * 1024;
    let budget = total - (total / 8).clamp(gib, 4 * gib);
    let want = budget / 2;
    // the host stays up whatever the jobs do: runyard.slice (every runner and runyard's services)
    // is limited to the budget and 512 MiB, leaving 512 MiB at least to the OS; runyard's own
    // services keep their room and are not what the kernel ends when the slice is full
    let slice_max = (budget + gib / 2).min(total - gib / 2);
    let got = must("systemctl show -p MemoryMax -p MemorySwapMax runyard.slice")?;
    for line in [
        format!("MemoryMax={slice_max}"),
        format!("MemorySwapMax={}", budget / 4),
    ] {
        if !got.lines().any(|l| l == line) {
            return Err(format!(
                "runyard.slice: expected {line}, systemd shows:\n{got}"
            ));
        }
    }
    if total - slice_max < gib / 2 {
        return Err(format!(
            "runyard.slice leaves the host less than 512 MiB of {total}"
        ));
    }
    // the release's own unit files (the scenario runs a stand-in runyard-master), loaded by this
    // systemd under names of their own, not started, without a daemon-reload (which would put
    // the unit files' limits back over those set at runtime)
    for (name, text) in [
        (
            "guardcheck.slice",
            include_str!("../../host/systemd/runyard-system.slice"),
        ),
        (
            "guardcheck-wreck.service",
            include_str!("../../host/systemd/runyard-wreck.service"),
        ),
        (
            "guardcheck-master.service",
            include_str!("../../host/systemd/runyard-master.service"),
        ),
    ] {
        let tmp = std::env::temp_dir().join(format!("runyard-systemd-test-{name}"));
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let (ok, out) = docker(&[
            "cp",
            &tmp.to_string_lossy(),
            &format!("{NAME}:/etc/systemd/system/{name}"),
        ])?;
        let _ = std::fs::remove_file(&tmp);
        if !ok {
            return Err(format!("docker cp {name}: {out}"));
        }
    }
    let got = must("systemctl show -p MemoryMin guardcheck.slice")?;
    if got.trim() != format!("MemoryMin={}", 256 * 1024 * 1024) {
        return Err(format!(
            "runyard-system.slice: expected MemoryMin=256M, systemd shows {got}"
        ));
    }
    for u in ["guardcheck-master.service", "guardcheck-wreck.service"] {
        let got = must(&format!("systemctl show -p OOMScoreAdjust {u}"))?;
        if got.trim() != "OOMScoreAdjust=-900" {
            return Err(format!(
                "{u}: expected OOMScoreAdjust=-900, systemd shows {got}"
            ));
        }
    }
    must("rm -f /etc/systemd/system/guardcheck*")?;
    let log = must("journalctl -u runyard-master.service --no-pager -o cat")?;
    if !log.contains("the rest stays for the OS, whatever the jobs do") {
        return Err(format!(
            "runyard-master did not say it limited runyard.slice:\n{log}"
        ));
    }
    c.ok("the host stays up whatever the jobs do: runyard.slice is limited to the jobs' budget and 512 MiB (MemoryMax, a quarter of the budget in swap), 512 MiB at least stays outside it for the OS; runyard's services keep 256 MiB (MemoryMin) and are not what the kernel ends (OOMScoreAdjust=-900)");
    for u in &running()? {
        let got = must(&format!(
            "systemctl show -p MemoryLow -p MemoryMax -p MemoryHigh -p MemorySwapMax -p IOWeight -p TasksMax {u}"
        ))?;
        let high: u64 = got
            .lines()
            .find_map(|l| l.strip_prefix("MemoryHigh="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if high < want || high > budget {
            return Err(format!(
                "{u}: MemoryHigh {high} is not between the share {want} and the budget {budget}:\n{got}"
            ));
        }
        for line in [
            format!("MemoryLow={want}"),
            format!("MemoryMax={budget}"),
            format!("MemorySwapMax={}", want / 4),
            "IOWeight=100".to_string(),
            "TasksMax=4096".to_string(),
        ] {
            if !got.lines().any(|l| l == line) {
                return Err(format!("{u}: expected {line}, systemd shows:\n{got}"));
            }
        }
        // where the memory controller is available to this systemd, the kernel has the limit
        let (_, max) = sh(&format!(
            "cat /sys/fs/cgroup$(systemctl show -p ControlGroup --value {u})/memory.max 2>/dev/null"
        ))?;
        // (the kernel rounds the limit down to whole pages)
        if max
            .trim()
            .parse::<u64>()
            .is_ok_and(|m| m > budget || budget - m > 65536)
        {
            return Err(format!(
                "{u}: memory.max is {} instead of {budget}",
                max.trim()
            ));
        }
    }
    // the thread default of a runner's jobs reaches its processes (EnvironmentFile, from seat-check)
    let cpus: u32 = must("nproc")?
        .trim()
        .parse()
        .map_err(|e| format!("nproc: {e}"))?;
    for u in &running()? {
        let pid = must(&format!("systemctl show -p MainPID --value {u}"))?;
        let env = must(&format!("tr '\\0' '\\n' < /proc/{}/environ", pid.trim()))?;
        let n: u32 = env
            .lines()
            .find_map(|l| l.strip_prefix("JULIA_NUM_THREADS="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if n == 0 || n > cpus || !env.lines().any(|l| l == format!("OMP_NUM_THREADS={n}")) {
            return Err(format!(
                "{u}: no thread default in its environment (JULIA_NUM_THREADS={n}, {cpus} CPUs):\n{env}"
            ));
        }
    }
    c.ok("a runner that takes a seat gets the thread default of its jobs' tools (JULIA_NUM_THREADS, OMP_NUM_THREADS, ...) in its environment, between 1 and the CPUs");
    let st = must("runyard status")?;
    if !st.contains("per job: ") || !st.contains("GiB memory kept for each job, up to") {
        return Err(format!("status does not show the share of a job:\n{st}"));
    }
    c.ok("a runner that takes a seat gets (memory - reserve) / seats as its protected share (MemoryLow), may grow to memory - reserve (MemoryMax, MemoryHigh between the two), a quarter of the share in swap, the same I/O weight and task limit as every runner; status shows it");
    wait_for("runyard-scout asked the stand-in GitHub", 20, &mut || {
        Ok(mock.lock().map(|m| m.with_token > 0).unwrap_or(false))
    })?;
    c.ok("runyard-scout asks GitHub with the owner's read token, which systemd hands it from /etc/runyard/tokens (LoadCredential); it cannot read the directory itself");
    wait_for(
        "runyard-scout asked again with the ETag of an answer it has",
        30,
        &mut || Ok(mock.lock().map(|m| m.not_modified > 0).unwrap_or(false)),
    )?;
    c.ok("runyard-scout asks again with the ETag of the answer it has (If-None-Match) and takes GitHub's 304 for that answer: a look that finds nothing changed does not count against the read token's rate limit");
    // runyard token: kept root-only, tried on each repository of the owner served here, listed,
    // removed; a token GitHub refuses is said, and the command fails
    let token = format!(
        "RUNYARD_TESTING=1 RUNYARD_GITHUB_API=http://{gw}:{port} RUNYARD_TOKENS=/root/tokens-test /var/lib/runyard-test/runyard token"
    );
    let set = must(&format!(
        "rm -rf /root/tokens-test && (umask 077; printf 'github_pat_%070d\\n' 9 > /root/pat) && {token} set acme --token-file /root/pat"
    ))?;
    let mode = must("stat -c '%a %U' /root/tokens-test /root/tokens-test/acme")?;
    if !set.contains("  ok  acme/")
        || mode.split_whitespace().collect::<Vec<_>>() != ["700", "root", "600", "root"]
    {
        return Err(format!(
            "token set did not store and check the token:\n{set}\n{mode}"
        ));
    }
    let list = must(&format!("{token} list"))?;
    if !list.contains("acme: read token stored") || !list.contains("  ok  acme/") {
        return Err(format!("token list:\n{list}"));
    }
    if let Ok(mut m) = mock.lock() {
        m.force_status = Some(401);
    }
    // the token file is read once and removed (registration_token::read_private_file)
    let (ok, refused) = sh(&format!(
        "(umask 077; printf 'github_pat_%070d\\n' 9 > /root/pat) && {token} set acme --token-file /root/pat"
    ))?;
    if let Ok(mut m) = mock.lock() {
        m.force_status = None;
    }
    if ok || !refused.contains("  XX  ") {
        return Err(format!(
            "a token GitHub refuses is not reported:\n{refused}"
        ));
    }
    let removed = must(&format!(
        "{token} remove acme && {token} remove acme && test ! -e /root/tokens-test/acme && echo gone"
    ))?;
    if !removed.contains("removed the read token for acme")
        || !removed.contains("there is no read token for acme")
        || !removed.contains("gone")
    {
        return Err(format!("token remove:\n{removed}"));
    }
    let (ok, bad) = sh(&format!(
        "{token} set 'not/an owner' --token-file /root/pat"
    ))?;
    if ok || !bad.contains("not a GitHub user or organization name") {
        return Err(format!("a bad owner name is not refused:\n{bad}"));
    }
    c.ok("runyard token: set stores the token root-only (0600 in 0700) and tries it on each repository served; list shows it; a token GitHub refuses fails the command; remove deletes it and says when there is none");
    // the daily cleanup: runner logs older than 14 days go, newer ones stay; free space per runner
    let cleaned = must(
        "d=$(ls -d /srv/runyard/*/actions-runner | head -1)/_diag && mkdir -p $d && touch -d '20 days ago' $d/Runner_old.log && touch $d/Runner_new.log && /var/lib/runyard-test/runyard host cleanup && ls $d",
    )?;
    if cleaned.contains("Runner_old.log")
        || !cleaned.contains("Runner_new.log")
        || !cleaned.contains("GiB")
    {
        return Err(format!(
            "the daily cleanup did not trim the runner logs:\n{cleaned}"
        ));
    }
    must("rm -f /srv/runyard/*/actions-runner/_diag/Runner_new.log")?;
    c.ok("the daily cleanup removes runner logs older than 14 days, keeps newer ones, and logs free space per runner");
    wait_for("status shows seats by demand", 30, &mut || {
        Ok(must("runyard status")?.contains("seats: to the repositories whose jobs are queued"))
    })?;
    c.ok("status: seats go to the repositories whose jobs are queued");
    // nothing queued: seats stay (by turns they would move after 5 s)
    let before = running()?;
    std::thread::sleep(Duration::from_secs(15));
    let after = running()?;
    if before != after {
        return Err(format!(
            "seats moved with nothing queued: {before:?} -> {after:?}"
        ));
    }
    c.ok("with nothing queued, seats stay where they are (15 s; turns would move them after 5 s)");
    // a job queued for a repository without a runner online: a seat moves to it
    let missing = GROUPS
        .iter()
        .find(|(g, _, _)| !after.iter().any(|u| group_of(u) == *g))
        .ok_or("every repository has a runner online")?;
    // a runner whose listener has just acknowledged a job (its log in _diag says so, seconds
    // before Runner.Worker starts) keeps its seat although another repository's job is queued
    let marks: Vec<String> = after
        .iter()
        .map(|u| {
            let wd = must(&format!("systemctl show -p WorkingDirectory --value {u}"))?;
            let wd = wd.trim();
            if wd.is_empty() {
                return Err(format!("{u} has no WorkingDirectory"));
            }
            let f = format!("{wd}/_diag/Runner_99991231-000000-utc.log");
            must(&format!(
                "mkdir -p {wd}/_diag && echo \"[$(date -u '+%Y-%m-%d %H:%M:%S')Z INFO BrokerMessageListener] Acknowledging runner request 'x'.\" > {f}"
            ))?;
            Ok(f)
        })
        .collect::<R<_>>()?;
    if let Ok(mut m) = mock.lock() {
        m.queued.insert(missing.1.to_string(), 1);
    }
    std::thread::sleep(Duration::from_secs(15));
    if running()? != after {
        return Err(format!(
            "a runner that had just taken a job gave its seat away: {after:?} -> {:?}",
            running()?
        ));
    }
    c.ok("a runner whose listener has just taken a job (its log says so, before Runner.Worker starts) keeps its seat");
    must(&format!("rm -f {}", marks.join(" ")))?;
    wait_for(
        &format!("a runner of {} is online", missing.1),
        40,
        &mut || {
            let r = running()?;
            Ok(r.iter().any(|u| group_of(u) == missing.0) && r.len() == 2)
        },
    )?;
    c.ok("a job queued for a repository with no runner online gets it a seat (still 2 online)");
    let log = must("journalctl -u runyard-master.service -o cat --no-pager")?;
    if !log.contains("job(s) queued for that repository") {
        return Err(format!(
            "runyard-master did not say why the seat moved:\n{log}"
        ));
    }
    c.ok("runyard-master's journal says which runner gave its seat, to whom and why");
    // the job is taken: nothing moves any more
    if let Ok(mut m) = mock.lock() {
        m.queued.clear();
    }
    std::thread::sleep(Duration::from_secs(5));
    let settled = running()?;
    std::thread::sleep(Duration::from_secs(12));
    if running()? != settled {
        return Err("seats kept moving after the queue emptied".into());
    }
    c.ok("once the queue is empty, seats stay again");
    // a private repository of the owner with no runner here: the host tells, and moves nothing
    let held = running()?;
    if let Ok(mut m) = mock.lock() {
        m.queued.insert(UNSERVED.to_string(), 2);
    }
    wait_for(
        "status names the repository with no runner",
        40,
        &mut || {
            Ok(must("runyard status")?.lines().any(|l| {
                l.trim_start_matches([' ', '!'])
                    .starts_with("repositories without runners:")
                    && l.contains(&format!("{UNSERVED} 2 queued"))
            }))
        },
    )?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    if !doctor.lines().any(|l| {
        l.starts_with("[WARN   ] seats") && l.contains(UNSERVED) && l.contains("runyard sync")
    }) {
        return Err(format!("doctor does not warn about {UNSERVED}:\n{doctor}"));
    }
    if running()? != held {
        return Err("seats moved for a repository with no runner here".into());
    }
    let log = must("journalctl -u runyard-scout.service -o cat --no-pager")?;
    if !log.contains(&format!("jobs of {UNSERVED} wait for runners like these")) {
        return Err(format!("runyard-scout did not log {UNSERVED}:\n{log}"));
    }
    if must("runyard status")?.contains("acme/archived") {
        return Err("an archived repository was looked at".into());
    }
    c.ok("queued jobs of a private repository with no runner here: status and doctor say to run sync; seats do not move");
    if let Ok(mut m) = mock.lock() {
        m.queued.remove(UNSERVED);
    }
    wait_for("the note goes away once nothing waits", 40, &mut || {
        Ok(!must("runyard status")?.contains("repositories without runners:"))
    })?;
    c.ok("the note goes away once its jobs no longer wait");
    // a runner with a job keeps its seat; the idle one gives its seat to the queued job
    let online = running()?;
    let busy = online.first().ok_or("no runner online")?.clone();
    let user = user_of(&busy)?;
    must(&format!(
        "systemd-run --unit=fake-job --uid={user} bash -c 'exec -a Runner.Worker sleep 300'"
    ))?;
    let other = GROUPS
        .iter()
        .find(|(g, _, _)| !online.iter().any(|u| group_of(u) == *g))
        .ok_or("every repository has a runner online")?;
    if let Ok(mut m) = mock.lock() {
        m.queued.insert(other.1.to_string(), 1);
    }
    wait_for(
        &format!("a runner of {} is online", other.1),
        40,
        &mut || {
            let r = running()?;
            Ok(r.iter().any(|u| group_of(u) == other.0) && r.len() == 2)
        },
    )?;
    if !running()?.contains(&busy) {
        return Err(format!("{busy} lost its seat while it had a job"));
    }
    c.ok("a runner with a job keeps its seat; the idle runner gives its seat to the queued job");
    must("systemctl stop fake-job")?;
    // a repository made public: its idle runner goes on standby and root empties its files
    let gone = running()?
        .into_iter()
        .find(|u| u != &busy)
        .ok_or("no idle runner online")?;
    let (gone_user, gone_repo) = (
        user_of(&gone)?,
        GROUPS
            .iter()
            .find(|(g, _, _)| *g == group_of(&gone))
            .map(|(_, r, _)| r.to_string())
            .ok_or("no repository for the runner")?,
    );
    let gone_home = must(&format!("getent passwd {gone_user} | cut -d: -f6"))?
        .trim()
        .to_string();
    must(&format!(
        "sudo -u {gone_user} mkdir -p {gone_home}/.cache/private-past"
    ))?;
    if let Ok(mut m) = mock.lock() {
        m.queued.clear();
        m.public.insert(gone_repo.clone());
    }
    wait_for(
        &format!("the runner of {gone_repo}, now public, goes on standby"),
        60,
        &mut || Ok(!running()?.contains(&gone)),
    )?;
    let said = must("journalctl -u runyard-master.service -o cat --no-pager")?;
    if sh(&format!("test -e {gone_home}/.cache"))?.0
        || !said.contains(&format!(
            "{gone} goes on standby, its home and work area emptied"
        ))
    {
        return Err(format!(
            "a runner of a repository made public kept its files, or the journal does not say so:\n{}",
            said.lines().rev().take(10).collect::<Vec<_>>().join("\n")
        ));
    }
    if !must("runyard status")?.contains("an idle one is stopped and its files are emptied") {
        return Err("status does not say what happens to a public repository's runners".into());
    }
    if let Ok(mut m) = mock.lock() {
        m.public.clear();
    }
    c.ok("a repository made public: its idle runner goes on standby at once, root empties its home and work area, and status says so");
    if let Ok(mut m) = mock.lock() {
        m.queued.clear();
    }
    // GitHub says the token expires in 5 days: status and doctor say to make a new one
    if let Ok(mut m) = mock.lock() {
        m.expires = Some(github_time(5));
    }
    // status exits 1 while a runner is between states (seat-check running), which is not
    // what this looks at: its text is read whatever its exit code
    wait_for("status shows the token's expiry", 60, &mut || {
        Ok(sh("runyard status")?
            .1
            .contains("read token: acme's expires in 5 day(s)"))
    })?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    if !doctor
        .lines()
        .any(|l| l.starts_with("[WARN   ] seats") && l.contains("acme's expires in 5 day(s)"))
    {
        return Err(format!(
            "doctor does not warn about the token's expiry:\n{doctor}"
        ));
    }
    if let Ok(mut m) = mock.lock() {
        m.expires = None;
    }
    wait_for(
        "the expiry note goes with a token that does not expire",
        60,
        &mut || {
            let (_, st) = sh("runyard status")?;
            Ok(st.contains("seats:") && !st.contains("read token: acme"))
        },
    )?;
    c.ok("a read token GitHub says expires within 14 days: status and doctor say so (from the answers' github-authentication-token-expiration)");
    // too many requests in a short time, though thousands are left of the hour's: a minute's
    // pause (GitHub gives no time), in which it is not asked, and then the queue again
    if let Ok(mut m) = mock.lock() {
        m.force_status = Some(429);
    }
    let paused = "journalctl -u runyard-scout --no-pager -o cat | grep -c 'GitHub asked for a pause.*asked again in' || true";
    wait_for("runyard-scout pauses", 90, &mut || {
        Ok(must(paused)?.trim() != "0")
    })?;
    if let Ok(mut m) = mock.lock() {
        m.force_status = None;
    }
    let asked = || mock.lock().map_or(0, |m| m.with_token);
    // the look during which GitHub refused may still end
    std::thread::sleep(std::time::Duration::from_secs(3));
    let before = asked();
    std::thread::sleep(std::time::Duration::from_secs(30));
    if asked() != before {
        return Err(format!(
            "runyard-scout asked GitHub {} time(s) in the pause it asked for",
            asked() - before
        ));
    }
    wait_for("GitHub is asked again after the pause", 60, &mut || {
        Ok(asked() > before)
    })?;
    wait_for("the queue is known again", 30, &mut || {
        let s = must("runyard status")?;
        Ok(s.contains("whose jobs are queued") && !s.contains("asked for a pause"))
    })?;
    c.ok("GitHub's secondary rate limit: runyard-scout does not ask for a minute, then knows the queue again");
    // GitHub refuses the token: back to turns, and doctor warns
    if let Ok(mut m) = mock.lock() {
        m.force_status = Some(401);
    }
    wait_for("status shows the fallback", 90, &mut || {
        Ok(must("runyard status")?.contains("GitHub rejected the read token for acme"))
    })?;
    c.ok("a token GitHub rejects: status says so and seats go by turns");
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    if !doctor
        .lines()
        .any(|l| l.starts_with("[WARN   ] seats") && l.contains("rejected the read token"))
    {
        return Err(format!(
            "doctor does not warn about the rejected token:\n{doctor}"
        ));
    }
    c.ok("doctor warns about the rejected token");
    // by turns, what the host shows stands in for the demand: a repository whose runners online
    // are all busy gets the seat of an idle runner after the dwell
    let t0 = running()?;
    let busy = t0
        .iter()
        .find(|u| GROUPS.iter().any(|(g, _, n)| *g == group_of(u) && *n > 1))
        .ok_or("no runner of a repository with two runners is online")?
        .clone();
    let user = user_of(&busy)?;
    must(&format!(
        "systemd-run --unit=fake-job2 --uid={user} bash -c 'exec -a Runner.Worker sleep 300'"
    ))?;
    wait_for("seats move by turns", 40, &mut || {
        let r = running()?;
        Ok(r.contains(&busy) && r.iter().filter(|u| group_of(u) == group_of(&busy)).count() == 2)
    })?;
    must("systemctl stop fake-job2")?;
    c.ok("by turns, a repository whose runners online are all busy gets an idle runner's seat after the dwell; the busy runner keeps its own");
    // no token at all: turns, and doctor does not count it as a problem
    if let Ok(mut m) = mock.lock() {
        m.force_status = None;
    }
    must("runyard token remove acme >/dev/null")?;
    wait_for("status shows no token", 90, &mut || {
        Ok(must("runyard status")?.contains("no read token for acme"))
    })?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    if !doctor.lines().any(|l| l.starts_with("[OK     ] seats")) {
        return Err(format!(
            "doctor counts a missing token as a problem:\n{doctor}"
        ));
    }
    c.ok("without a token: turns, and doctor reports it as OK (the token is optional)");
    // nothing left frozen, every runner either running or waiting
    let frozen = must("systemctl show -p FreezerState 'runyard-runner@*' | sort | uniq -c")?;
    if frozen.contains("frozen") {
        return Err(format!("a runner was left frozen: {frozen}"));
    }
    c.ok("no runner left frozen");
    names(&mut c)?;
    direct(&mut c)?;
    organization(&mut c, mock)?;
    supervised(&mut c)?;
    placed(&mut c)?;
    Ok(c)
}

/// The manifest: everything runyard placed after all of the above is known to its release, a
/// unit and a file that the release before placed and the next does not are removed by the
/// switch and put back by a rollback, and what no release placed is reported, never removed.
fn placed(c: &mut Check) -> R<()> {
    // the findings of doctor's `unexpected` about what runyard left (src/host/observe/footprint.rs);
    // the container's own processes and services are not this case's
    let footprint = |doctor: &str| -> Vec<String> {
        doctor
            .lines()
            .find(|l| l.contains("] unexpected"))
            // an OK line says what is accounted for, in words the findings also use
            .filter(|l| !l.starts_with("[OK"))
            .and_then(|l| l.split_once("unexpected"))
            .map(|(_, rest)| rest.trim())
            .unwrap_or("")
            .split("; ")
            .filter(|f| {
                [
                    "named as runyard's",
                    "no longer uses",
                    "next update removes it",
                    "a runner recorded on this host needs it",
                    "runner user ",
                ]
                .iter()
                .any(|m| f.contains(m))
            })
            .map(String::from)
            .collect()
    };
    // the test's own copy of the program for runyard-scout is no part of a host: it goes first
    must("systemctl stop runyard-scout.service && rm -rf /var/lib/runyard-test")?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    if !doctor.contains("] unexpected") {
        return Err(format!("doctor has no check unexpected:\n{doctor}"));
    }
    let left = footprint(&doctor);
    if !left.is_empty() {
        return Err(format!(
            "after every check above, runyard left what its records do not account for:\n{}\n\n{doctor}",
            left.join("\n")
        ));
    }
    c.ok("after every check above (runners added, removed with --purge, renamed, updates and rollbacks), everything named as runyard's on the host is accounted for by a runner record or a kept release (doctor: unexpected)");
    // the release in use pretends it placed a timer of its own and a file the next one drops
    let cur = must("readlink /opt/runyard/current | xargs basename")?
        .trim()
        .to_string();
    must(&format!(
        "cd /opt/runyard/releases/{cur} && python3 - <<'PY'
import json
m = json.load(open('manifest.json'))
m['units'].append('runyard-gone.timer')
m['files'].append('/etc/modprobe.d/runyard-gone.conf')
json.dump(m, open('manifest.json', 'w'))
PY
printf '[Timer]\\nOnCalendar=yearly\\nUnit=runyard-cleanup.service\\n[Install]\\nWantedBy=timers.target\\n' > units/runyard-gone.timer
cp units/runyard-gone.timer /etc/systemd/system/ && echo x > /etc/modprobe.d/runyard-gone.conf
systemctl daemon-reload && systemctl enable -q --now runyard-gone.timer"
    ))?;
    let id = must("/root/runyard host release stage 2222222 | tail -1")?;
    let id = id.trim().rsplit(' ').next().unwrap_or("").to_string();
    let (ok, out) = sh(&format!(
        "/root/runyard host release switch {id} 2>&1; systemctl daemon-reload"
    ))?;
    let (unit_left, _) = sh("test -e /etc/systemd/system/runyard-gone.timer")?;
    let (file_left, _) = sh("test -e /etc/modprobe.d/runyard-gone.conf")?;
    let (active, _) = sh("systemctl is-active -q runyard-gone.timer")?;
    if !ok || unit_left || file_left || active || !out.contains("removed runyard-gone.timer") {
        return Err(format!(
            "the switch left what only the release before placed:\n{out}\nunit {unit_left}, file {file_left}, active {active}"
        ));
    }
    c.ok("a switch turns off and removes a unit and a file that the release before placed and the new one does not");
    let (ok, out) = sh("/root/runyard host release rollback 2>&1")?;
    let (back, _) = sh("test -e /etc/systemd/system/runyard-gone.timer")?;
    if !ok || !back {
        return Err(format!(
            "a rollback did not put back the units of the release it went back to:\n{out}"
        ));
    }
    let (ok, out) = sh(&format!(
        "/root/runyard host release switch {id} 2>&1; systemctl daemon-reload"
    ))?;
    let (unit_left, _) = sh("test -e /etc/systemd/system/runyard-gone.timer")?;
    if !ok || unit_left {
        return Err(format!("the switch again left runyard-gone.timer:\n{out}"));
    }
    c.ok("a rollback puts back the units of the release it returns to, and the next switch removes them again");
    // what no release placed: reported by doctor, left in place
    must(
        "touch /var/lib/runyard/leftover && cp /etc/systemd/system/runyard-cleanup.timer /etc/systemd/system/runyard-stray.timer",
    )?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    let left = footprint(&doctor).join("\n");
    let (kept, _) =
        sh("test -e /var/lib/runyard/leftover && test -e /etc/systemd/system/runyard-stray.timer")?;
    if !doctor.contains("[WARN   ] unexpected")
        || !left.contains("file /var/lib/runyard/leftover is named as runyard's")
        || !left.contains("unit file runyard-stray.timer is named as runyard's")
        || !kept
    {
        return Err(format!(
            "doctor did not report what no release placed, or it was removed:\n{doctor}"
        ));
    }
    must("rm -f /var/lib/runyard/leftover /etc/systemd/system/runyard-stray.timer")?;
    c.ok(
        "doctor reports what no release placed in runyard's places as unknown and leaves it alone",
    );
    Ok(())
}

/// runyard-update (`host supervise`): the version in use runs the new one's bootstrap and checks
/// the host after the switch. The new program is a stand-in whose bootstrap stages this program
/// as a release and switches to it: once saying the version it is (it works), once saying
/// another (it does not, and the host goes back).
fn supervised(c: &mut Check) -> R<()> {
    let stand_in = |says: &str, master: &str| {
        format!(
            "mkdir -p /root/newprog && printf '%s\\n' '#!/bin/sh' 'case \"$1\" in' '--version) {says};;' 'host) id=$(/root/runyard host release stage 1111111 | tail -1 | awk \"{{print \\$NF}}\"); /root/runyard host release switch \"$id\" && systemctl daemon-reload && systemctl {master} runyard-master;;' 'esac' > /root/newprog/new && chmod +x /root/newprog/new"
        )
    };
    must("rm -f /var/lib/runyard/follow/bad /var/lib/runyard/follow/last")?;
    // works: the program in use after the switch says what the new one said
    must(&stand_in("/root/runyard --version", "restart"))?;
    let before = must("readlink /opt/runyard/current")?;
    let (ok, out) = sh(
        "/root/runyard host supervise --new /root/newprog/new --token v9.9.8 --drain-timeout 60 2>&1",
    )?;
    let now = must("readlink /opt/runyard/current")?;
    let last = must("cat /var/lib/runyard/follow/last")?;
    if !ok || now == before || !last.contains(" ok installed v9.9.8") {
        return Err(format!(
            "a new version that works was not kept:\n{out}\n{last}"
        ));
    }
    c.ok("runyard-update keeps a new version that works: the program in use says what it should, runyard-master is up, doctor finds no new fault");
    // does not work: runyard-master stays down after the switch, and the program says another version
    must(&stand_in("echo runyard 9.9.9 \\(0000000\\)", "stop"))?;
    let before = now;
    let (ok, out) = sh(
        "/root/runyard host supervise --new /root/newprog/new --token v9.9.9 --drain-timeout 60 2>&1",
    )?;
    let now = must("readlink /opt/runyard/current")?;
    let last = must("cat /var/lib/runyard/follow/last")?;
    let bad = must("cat /var/lib/runyard/follow/bad")?;
    let (master, _) = sh("systemctl is-active -q runyard-master")?;
    if ok
        || now != before
        || !last.contains(" rolled-back v9.9.9 was installed and taken back")
        || !bad.starts_with("v9.9.9 ")
        || !master
    {
        return Err(format!(
            "a new version that does not work was not taken back:\n{out}\nlast: {last}\nbad: {bad}\nmaster active: {master}"
        ));
    }
    c.ok("runyard-update takes back a new version that does not work (drained, runyard-master started again) and records it as bad, so that follow never installs it again");
    Ok(())
}

/// A runner named the way of 0.10: user, unit of the template, slice and status from
/// `owner/repo` and its number. The registration is a stand-in (no GitHub); `start` installs the
/// service of a registered runner that has none.
fn names(c: &mut Check) -> R<()> {
    let out = must("runyard host names acme/Delta.jl 1")?;
    let get = |k: &str| -> R<String> {
        out.lines()
            .find_map(|l| l.strip_prefix(&format!("{k} ")))
            .map(str::to_string)
            .ok_or(format!("runyard host names gave no {k}: {out}"))
    };
    let (key, unit, slice, user) = (get("key")?, get("unit")?, get("slice")?, get("user")?);
    let home = format!("/srv/runyard/{key}");
    must(&format!(
        "mkdir -p /srv/runyard && useradd --create-home --home-dir {home} --shell /bin/bash --user-group {user} && mkdir -p {home}/actions-runner/bin {home}/work && printf '#!/bin/sh\nexec sleep infinity\n' > {home}/actions-runner/bin/Runner.Listener && chmod 755 {home}/actions-runner/bin/Runner.Listener && printf '#!/bin/sh\nrm -f .runner .credentials\n' > {home}/actions-runner/config.sh && chmod 755 {home}/actions-runner/config.sh && printf '{{\"agentName\": \"h-1\", \"gitHubUrl\": \"https://github.com/acme/Delta.jl\"}}' > {home}/actions-runner/.runner && printf 'ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh\\nACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh\\n' > {home}/actions-runner/.env && chown -R {user}:{user} {home} && chmod 750 {home} && printf '{{\"instance\": \"{key}\", \"url\": \"https://github.com/acme/Delta.jl\", \"runner_name\": \"h-1\", \"labels\": \"\"}}\n' > /etc/runyard/instances/{key}.json"
    ))?;
    // the stand-ins of the scenarios before are removed, so that the seat stays with this runner;
    // by hand, as `runyard remove` would: their files, units and users, and all the seats keep about
    // them (doctor's `unexpected` reads the seats too)
    must(
        "systemctl stop 'runyard-runner@acme.*' && rm -f /run/runyard-seats/*.runyard-runner@acme.* /run/runyard-job/*.runyard-runner@acme.* && systemctl disable 'runyard-runner@acme.*' 2>/dev/null; for g in alpha beta gamma; do rm -rf /etc/runyard/instances/acme.$g.* /srv/runyard/acme.$g.* /etc/systemd/system/runyard-runner@acme.$g.* /etc/systemd/system/runyard-acme_$g.slice; systemctl stop runyard-acme_$g.slice; for u in $(cut -d: -f1 /etc/passwd | grep \"^ry-$g-\"); do userdel $u; done; done; systemctl daemon-reload; true",
    )?;
    // a runner is ordered after the clock check: while one runs, systemd holds the runner's start
    // in its queue ("inactive (dead)", nothing in its journal), which is no failure
    must(
        "printf '[Unit]\nDescription=stand-in clock check\n[Service]\nType=oneshot\nExecStart=/bin/sleep 12\n' > /etc/systemd/system/runyard-clock.service && systemctl daemon-reload && systemctl --no-block start runyard-clock.service && sleep 1",
    )?;
    let (ok, started) = sh("runyard start 'acme/Delta.jl#1'")?;
    must("rm -f /etc/systemd/system/runyard-clock.service && systemctl daemon-reload")?;
    if !ok {
        return Err(format!("runyard start acme/Delta.jl#1 failed:\n{started}"));
    }
    if !started.contains("still queued to start") {
        return Err(format!(
            "the start was not held behind the clock check, so the case was not tried:\n{started}"
        ));
    }
    c.ok("a start that systemd holds in its queue (behind the clock check) is waited for, not taken for a failure");
    let rec = must(&format!("cat /etc/runyard/instances/{key}.unit"))?;
    if rec.trim() != unit {
        return Err(format!("the record names {} instead of {unit}", rec.trim()));
    }
    let u = must(&format!("systemctl show -p User --value {unit}"))?;
    if u.trim() != user {
        return Err(format!("{unit} runs as {} instead of {user}", u.trim()));
    }
    c.ok("start installs a registered runner's unit from the template: runyard-runner@owner.repo.n, user ry-...");
    wait_for(&format!("{unit} is running"), 60, &mut || {
        Ok(running()?.contains(&unit))
    })?;
    let cg = must(&format!("systemctl show -p ControlGroup --value {unit}"))?;
    if !cg
        .trim()
        .ends_with(&format!("/runyard.slice/{slice}/{unit}"))
    {
        return Err(format!("{unit} runs in {} instead of {slice}", cg.trim()));
    }
    let pid = must(&format!("systemctl show -p MainPID --value {unit}"))?;
    let owner = must(&format!("ps -o user= -p {}", pid.trim()))?;
    if owner.trim() != user {
        return Err(format!(
            "the runner process runs as {} instead of {user}",
            owner.trim()
        ));
    }
    c.ok("the template runner takes a seat, runs as its own user in its repository's slice");
    let (ok, st) = sh("runyard status --verbose")?;
    if !ok {
        let why = must(
            "ls /run/runyard-seats; journalctl -u runyard-master.service -o cat --no-pager | tail -40",
        )?;
        return Err(format!("runyard status --verbose failed:\n{st}\n{why}"));
    }
    if !st.contains("acme/Delta.jl #1") {
        return Err(format!(
            "status --verbose does not show acme/Delta.jl #1:\n{st}"
        ));
    }
    c.ok("status shows the runner as owner/repo #n");
    // the hooks run in the runner's unit, as under the real runner: this shell joins its listener
    // subgroup first (a job-started hook checks that its unit holds a seat, 0.19)
    let cg = cg.trim().to_string();
    let hook_in = |what: &str, inside: bool| {
        sh(&format!(
            "printf '{{\"repository\": {{\"full_name\": \"acme/Delta.jl\", \"private\": true}}}}' > /tmp/private.json && chmod 644 /tmp/private.json && {}cd {home} && exec runuser -u {user} -- env -i HOME={home} PATH=/usr/bin:/bin GITHUB_REPOSITORY=acme/Delta.jl GITHUB_EVENT_NAME=push GITHUB_EVENT_PATH=/tmp/private.json GITHUB_JOB=test GITHUB_RUN_ID=1 /usr/local/bin/runyard hook {what} 2>&1",
            if inside {
                format!("echo $$ > /sys/fs/cgroup{cg}/listener/cgroup.procs && ")
            } else {
                String::new()
            }
        ))
    };
    let hook = |what: &str| hook_in(what, true);
    let (ok, out) = hook_in("job-started", false)?;
    if ok || !out.contains("could not tell which runner unit runs this job") {
        return Err(format!(
            "a job-started hook outside a runner unit was not refused:\n{out}"
        ));
    }
    let (ok, out) = hook("job-started")?;
    if !out.contains("this runner holds one of this host's") {
        return Err(format!(
            "the job-started hook in the runner's unit did not find its seat:\n{out}"
        ));
    }
    c.ok("a job runs only in a runner unit that holds a seat: the job-started hook finds the seat of its unit, and refuses a job it cannot place");
    if !ok || !out.contains(&format!("instance={key}")) {
        return Err(format!(
            "the job-started hook does not know the ry- user:\n{out}"
        ));
    }
    let (ok, out) = hook("job-completed")?;
    if !ok {
        return Err(format!("the job-completed hook failed:\n{out}"));
    }
    c.ok("the job hooks find the runner of an ry- user (its home names the runner)");
    let (ok, out) = sh("runyard remove 'acme/Delta.jl#1' --purge --yes --unregister-later")?;
    if !ok {
        return Err(format!("remove failed:\n{out}"));
    }
    let (_, left) = sh(&format!(
        "systemctl is-active {unit}; getent passwd {user}; ls -d {home} /etc/systemd/system/{unit}.d /etc/systemd/system/{slice} 2>&1; ls /etc/systemd/system/runyard-runner@.service"
    ))?;
    if left.contains(&format!("{user}:"))
        || !left.contains("No such file")
        || left.contains("\nactive")
    {
        return Err(format!("remove left something behind:\n{left}"));
    }
    if !left.contains("/etc/systemd/system/runyard-runner@.service") {
        return Err(format!("remove deleted the template:\n{left}"));
    }
    c.ok("remove --purge stops the runner and deletes its user, files, drop-ins and slice; the template stays");
    Ok(())
}

/// A runner registered for runyard to keep its version (0.18): systemd runs its listener
/// directly, and runner-update moves it to a new actions/runner (a stand-in tarball checked
/// against the digest of a stand-in release), or back to its files when it does not stay up.
fn direct(c: &mut Check) -> R<()> {
    let out = must("runyard host names acme/Echo.jl 1")?;
    let get = |k: &str| -> R<String> {
        out.lines()
            .find_map(|l| l.strip_prefix(&format!("{k} ")))
            .map(str::to_string)
            .ok_or(format!("runyard host names gave no {k}: {out}"))
    };
    let (key, unit, user) = (get("key")?, get("unit")?, get("user")?);
    let home = format!("/srv/runyard/{key}");
    let rd = format!("{home}/actions-runner");
    // a stand-in listener that says which version it is and stays up (or, for 2.341.0, fails)
    let listener = |v: &str, ok: bool| {
        format!(
            "printf '#!/bin/sh\\necho \"listener {v} $*\"\\n{}\\n' > bin/Runner.Listener && chmod 755 bin/Runner.Listener && echo {v} > bin/VERSION",
            if ok { "sleep infinity" } else { "exit 2" }
        )
    };
    // The stand-in listener ends its job on SIGINT, the stop signal of a runner unit, as the real
    // one cancels its job. Started with `&` by a non-interactive sh, the stand-in worker and its
    // sleeps ignore SIGINT, so without this every restart of the unit with a job running waited
    // for TimeoutStopSec (5 min) and a SIGKILL.
    must(&format!(
        "useradd --create-home --home-dir {home} --shell /bin/bash --user-group {user} && mkdir -p {rd}/bin {rd}/_diag {home}/work && cd {rd} && {} && printf '{{\"agentName\": \"h-1\", \"gitHubUrl\": \"https://github.com/acme/Echo.jl\"}}' > .runner && printf 'ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh\\nACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh\\n' > .env && chown -R {user}:{user} {home} && chmod 750 {home} && printf '{{\"instance\": \"{key}\", \"url\": \"https://github.com/acme/Echo.jl\", \"runner_name\": \"h-1\", \"labels\": \"\", \"start\": \"direct\", \"runner_version\": \"2.339.0\"}}\\n' > /etc/runyard/instances/{key}.json",
        "printf '#!/bin/sh\\ntrap \"kill -TERM 0; exit 0\" INT\\ncd _diag\\nrm -rf probe.txt users.txt tar.txt ro.txt bus.txt t x t.tgz\\n([ -w /run/dbus/system_bus_socket ] && echo reachable || echo hidden) > bus.txt\\n(: > ../planted) 2>/dev/null && echo writable > ro.txt || echo read-only > ro.txt\\nmkdir -p t/a/b x && echo x > t/a/b/f && tar czf t.tgz -C t a && tar xzf t.tgz -C x > tar.txt 2>&1; echo rc=$? >> tar.txt\\n/usr/local/bin/runyard host net-probe --denied 192.168.77.1 --allowed 198.51.100.1 --allowed 127.0.0.1 > probe.tmp 2>&1; mv probe.tmp probe.txt; ps -eo user= | sort -u > users.txt\\n[ -x ../isolated.py ] && python3 ../isolated.py > isolated.tmp 2>&1 && mv isolated.tmp isolated.txt\\n../bin/Runner.Worker &\\nu=$(sed -n \"s|.*/\\\\(runyard-runner@[^/]*\\\\.service\\\\)/.*|\\\\1|p\" /proc/self/cgroup | head -1)\\nwhile :; do { for p in /run/runyard-seats /run/runyard-scout /run/runyard-scout/out /var/lib/runyard; do ls -A $p > /dev/null 2>&1 && echo \"$p readable\" || echo \"$p hidden\"; done; cat /run/runyard-job/seat.$u > /dev/null 2>&1 && echo own-seat readable || echo own-seat hidden; cat /run/runyard-job/seat.runyard-runner@acme.other.1.service > /dev/null 2>&1 && echo other-seat readable || echo other-seat hidden; } > state.tmp; mv state.tmp state.txt; sleep 1; done\\n' > bin/Runner.Listener && chmod 755 bin/Runner.Listener && printf '#!/bin/sh\\nrm -f worker.txt\\nsleep 1000 &\\nsleep 1000\\necho rc=$? > worker.txt\\n' > bin/Runner.Worker && chmod 755 bin/Runner.Worker && echo 2.339.0 > bin/VERSION"
    ))?;
    let (ok, started) = sh("runyard start 'acme/Echo.jl#1'")?;
    if !ok {
        return Err(format!("runyard start acme/Echo.jl#1 failed:\n{started}"));
    }
    wait_for(&format!("{unit} is running"), 60, &mut || {
        Ok(running()?.contains(&unit))
    })?;
    let pid = must(&format!("systemctl show -p MainPID --value {unit}"))?;
    let args = must(&format!("ps -o args= -p {}", pid.trim()))?;
    let tree = must(&format!(
        "systemd-cgls --no-pager -u {unit} 2>/dev/null || true"
    ))?;
    if !args.contains("Runner.Listener run --startuptype service --once")
        || tree.contains("runsvc")
        || tree.contains("node")
    {
        return Err(format!(
            "{unit} does not run its listener directly: main process {args}\n{tree}"
        ));
    }
    let props = must(&format!(
        "systemctl show -p KillSignal -p Restart -p RestartPreventExitStatus -p StartLimitBurst {unit}"
    ))?;
    if !props.contains("KillSignal=2")
        || !props.contains("Restart=always")
        || !props.contains("RestartPreventExitStatus=1 5 7")
        || !props.contains("StartLimitBurst=60")
    {
        return Err(format!(
            "{unit} lacks the settings of RunnerService.js:\n{props}"
        ));
    }
    c.ok("a runner registered for runyard to keep its version runs Runner.Listener directly for one job a start (run --once; no runsvc.sh, no node), stopped with SIGINT, not restarted after 1, 5 or 7");
    // the job apart from the listener: runyard-master moves what the listener started into "job"
    let props = must(&format!(
        "systemctl show -p Delegate -p OOMPolicy -p ControlGroup {unit}"
    ))?;
    if !props.contains("Delegate=yes") || !props.contains("OOMPolicy=continue") {
        return Err(format!("{unit} does not delegate its cgroup:\n{props}"));
    }
    let cg = format!(
        "/sys/fs/cgroup{}",
        props
            .lines()
            .find_map(|l| l.strip_prefix("ControlGroup="))
            .unwrap_or_default()
    );
    let procs = |sub: &str| -> R<String> {
        must(&format!(
            "for p in $(cat {cg}/{sub}/cgroup.procs 2>/dev/null); do cat /proc/$p/comm; done | sort | tr '\\n' ' '"
        ))
    };
    // (the resident runyard-master may have moved it into "job" already)
    wait_for("the stand-in listener started its worker", 30, &mut || {
        Ok(procs("listener")?.contains("Runner.Worker") || procs("job")?.contains("Runner.Worker"))
    })?;
    must("/root/runyard host master --once >/dev/null 2>&1 || true")?;
    let (l, j) = (procs("listener")?, procs("job")?);
    // (the stand-in listener's own `sleep 1` may be in either for a moment)
    if !l.contains("Runner.Listener") || l.contains("Runner.Worker") || !j.contains("Runner.Worker")
    {
        return Err(format!(
            "the job was not moved apart from the listener: listener: {l}; job: {j}"
        ));
    }
    let restarts = must(&format!("systemctl show -p NRestarts --value {unit}"))?;
    must(&format!("/root/runyard host stop-job {unit}"))?;
    // the steps are killed, Runner.Worker is kept: it sees its step end with 137 (SIGKILL) and
    // goes on to report the job (here: it writes the status down and ends)
    wait_for("the stand-in worker saw its step killed", 10, &mut || {
        Ok(sh(&format!("grep -qx rc=137 {rd}/_diag/worker.txt"))?.0)
    })?;
    wait_for("the job's processes end", 10, &mut || {
        Ok(procs("job")?.trim().is_empty() && !procs("listener")?.contains("Runner.Worker"))
    })?;
    let after = must(&format!("systemctl show -p NRestarts --value {unit}"))?;
    if !running()?.contains(&unit)
        // (the stand-in listener's own `sleep 1` counts as the listener's)
        || procs("listener")?
            .split_whitespace()
            .filter(|c| *c != "sleep")
            .collect::<Vec<_>>()
            != ["Runner.Listener"]
        || after != restarts
    {
        return Err(format!(
            "ending the job took the listener with it: {}; restarts {restarts} -> {after}",
            procs("listener")?
        ));
    }
    c.ok("the runner unit keeps its job apart from its listener: runyard-master moves Runner.Worker and its children into the subgroup job; ending the job (host stop-job, as M4 does) kills its steps at once, keeps Runner.Worker to report the failure, and the listener stays online without a restart");
    c.not_here("the kernel kills the whole job, not the listener, when the unit runs out of memory (memory.oom.group, OOMPolicy=continue), and protects the listener's memory (memory.low): this container has no memory controller; verify on a real host");
    // what a job sees and reaches
    let probe = |c: &str| -> R<String> {
        wait_for(c, 30, &mut || {
            Ok(sh(&format!("test -s {rd}/_diag/probe.txt"))?.0)
        })?;
        must(&format!(
            "cat {rd}/_diag/probe.txt; echo; cat {rd}/_diag/users.txt"
        ))
    };
    // tar (GNU tar 1.35 of Ubuntu 26.04) makes nested directories with openat2, which
    // RestrictSUIDSGID refuses with ENOSYS ("Cannot mkdir: Function not implemented"): seen on a
    // real host in actions/checkout
    let untar = |c: &str| -> R<()> {
        wait_for(c, 30, &mut || {
            Ok(sh(&format!("test -s {rd}/_diag/probe.txt"))?.0)
        })?;
        let t = must(&format!("cat {rd}/_diag/tar.txt"))?;
        if t.trim() != "rc=0" {
            return Err(format!("a job cannot unpack a tar archive:\n{t}"));
        }
        Ok(())
    };
    let seen = probe("the job's network probe")?;
    untar("the job's tar")?;
    c.ok("a job unpacks a tar archive with nested directories (GNU tar's openat2 is not refused)");
    let ro = must(&format!("cat {rd}/_diag/ro.txt; ls -a {rd}"))?;
    if !ro.starts_with("read-only") || ro.contains("planted") {
        return Err(format!(
            "a job could write to its runner's directory (outside _diag):\n{ro}"
        ));
    }
    c.ok("a job cannot change its runner's directory (read-only to the unit but for _diag): nothing it leaves there reaches the next job");
    if sh("test -S /run/dbus/system_bus_socket")?.0 {
        let bus = must(&format!("cat {rd}/_diag/bus.txt"))?;
        if bus.trim() != "hidden" {
            return Err(format!("a job can reach the system bus: {bus}"));
        }
        c.ok("a job cannot reach the system bus (nor Avahi's socket): no daemon browses or announces on the LAN for it");
    } else {
        c.not_here("a job cannot reach the system bus: this container runs no system bus");
    }
    // what runyard keeps about the host is about every repository it serves: a job sees none of
    // it, also after runyard-scout's directory was made anew while the job runs, and of what
    // root wrote for the job hooks it reads its own runner's only
    let other = "/run/runyard-job/seat.runyard-runner@acme.other.1.service";
    must(&format!(
        "echo 1 > {other} && chmod 640 {other} && if systemctl is-active -q runyard-scout.service; then systemctl restart runyard-scout.service; else rm -rf /run/runyard-scout/out && mkdir -p /run/runyard-scout/out && echo x > /run/runyard-scout/out/demand.json; fi; sleep 2; rm -f {rd}/_diag/state.txt"
    ))?;
    wait_for("the job's look at the host's state", 30, &mut || {
        Ok(sh(&format!("test -s {rd}/_diag/state.txt"))?.0)
    })?;
    let state = must(&format!("cat {rd}/_diag/state.txt; rm -f {other}"))?;
    let want = "/run/runyard-seats hidden\n/run/runyard-scout hidden\n/run/runyard-scout/out hidden\n/var/lib/runyard hidden\nown-seat readable\nother-seat hidden";
    if state.trim() != want {
        return Err(format!(
            "a job sees runyard's state of the host, or not what root wrote for its own runner:\n{state}\n{}",
            must("ls -la /run/runyard-job /run/runyard-scout /run/runyard-seats")?
        ));
    }
    c.ok("a job sees nothing of what runyard keeps about the host (the seats, what runyard-scout found, the records of past jobs), also after runyard-scout's directory was made anew during the job; of what root wrote for the job hooks it reads its own runner's only");
    if c.enforced && !seen.contains("192.168.77.1: denied")
        || !seen.contains("198.51.100.1: allowed")
        || !seen.contains("127.0.0.1: allowed")
    {
        return Err(format!(
            "a job could reach the LAN, or not the internet or localhost:\n{seen}"
        ));
    }
    let users: Vec<&str> = seen
        .lines()
        .skip_while(|l| !l.is_empty())
        .filter(|l| !l.is_empty())
        .collect();
    if users != [user.as_str()] {
        return Err(format!("a job sees processes of other users: {users:?}"));
    }
    if c.enforced {
        c.ok("a job reaches the internet and localhost but not the LAN, and sees no process of another user (not even root's)");
    } else {
        c.ok("a job sees no process of another user (not even root's)");
        c.not_here(&format!(
            "a job reaches the internet but not the LAN: {NO_IP_LISTS}"
        ));
        c.not_here(&format!(
            "an exception (allow-networks CIDR:reason) opens that address to jobs: {NO_IP_LISTS}"
        ));
    }
    if c.enforced {
        must(
            "runyard config set allow-networks 192.168.77.1/32:lab-test-printer >/dev/null && /root/runyard host network-check >/dev/null",
        )?;
        // without the last answer, which the wait would take for the new one
        must(&format!(
            "rm -f {rd}/_diag/probe.txt && systemctl restart {unit}"
        ))?;
        let seen = probe("the job's network probe with an exception")?;
        if !seen.contains("192.168.77.1: NOT DENIED") {
            return Err(format!("the exception did not open 192.168.77.1:\n{seen}"));
        }
        must(
            "runyard config set allow-networks none >/dev/null && /root/runyard host network-check >/dev/null",
        )?;
        c.ok(
            "an exception with its reason (allow-networks CIDR:reason) opens that address to jobs",
        );
        must(
            "runyard config set deny-networks 198.51.100.0/24:test-campus >/dev/null && /root/runyard host network-check >/dev/null",
        )?;
        must(&format!(
            "rm -f {rd}/_diag/probe.txt && systemctl restart {unit}"
        ))?;
        let seen = probe("the job's network probe with a range declared to deny")?;
        if !seen.contains("198.51.100.1: DENIED") {
            return Err(format!("deny-networks did not close 198.51.100.1:\n{seen}"));
        }
        must(
            "runyard config set deny-networks none >/dev/null && /root/runyard host network-check >/dev/null",
        )?;
        c.ok("a range declared to deny (deny-networks CIDR:reason) keeps jobs off it, past the private ones");
        isolated(c, &unit, &rd)?;
        // the restart above started the stand-in's job again: end it, so that the runner is idle
        must(&format!("/root/runyard host stop-job {unit}"))?;
        wait_for("the job's processes end", 10, &mut || {
            Ok(procs("job")?.trim().is_empty() && !procs("listener")?.contains("Runner.Worker"))
        })?;
    }
    // what a job may leave for the next one when the job-completed hook does not run (a job can
    // stop it): files in the tool cache and the home, a changed shell init file, a process that
    // got out of the unit. Root takes them away before the runner starts again.
    must(&format!("systemctl stop {unit}"))?;
    must(&format!(
        "sudo -u {user} bash -c 'mkdir -p {home}/work/_tool/planted {home}/.cache/planted && echo evil > {home}/.bashrc' && systemd-run --quiet --uid={user} --unit=escaped sleep 600"
    ))?;
    must(&format!("systemctl start {unit}"))?;
    wait_for("the runner's leftovers are gone", 20, &mut || {
        Ok(!sh("systemctl is-active --quiet escaped")?.0
            && !sh(&format!("test -e {home}/work/_tool/planted"))?.0)
    })?;
    if sh(&format!("test -e {home}/.cache"))?.0
        || !sh(&format!("cmp -s /etc/skel/.bashrc {home}/.bashrc"))?.0
        || sh(&format!("test \"$(stat -c %U {home}/.bashrc)\" = {user}")).map(|(ok, _)| !ok)?
    {
        return Err(format!(
            "the runner started with what the last job left:\n{}",
            must(&format!("ls -la {home} {home}/work"))?
        ));
    }
    let said = must(&format!(
        "journalctl -q -u {unit} --since=-2min -o cat | grep 'removed what the last job left' || true"
    ))?;
    if !said.contains("~/.cache")
        || !said.contains("~/work/_tool")
        || !said.contains("killed processes")
    {
        return Err(format!(
            "the runner's journal does not say what root took away: {said}"
        ));
    }
    // the start above started the stand-in's job again: end it, so that the runner is idle
    must(&format!("/root/runyard host stop-job {unit}"))?;
    wait_for("the job's processes end", 10, &mut || {
        Ok(procs("job")?.trim().is_empty() && !procs("listener")?.contains("Runner.Worker"))
    })?;
    c.ok("before each start, root puts the runner back to a clean state: what the last job left in its home and tool cache, a changed shell init file and a process that got out of the unit are gone, and the journal names them");
    // what doctor sees on the host: a runner user's process outside the runners' units fails;
    // a service nobody declared is unknown until it is declared with a reason
    must(&format!(
        "systemd-run --quiet --uid={user} --unit=leak sleep 600 && systemd-run --quiet --unit=stray sleep 600"
    ))?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    let line = doctor
        .lines()
        .find(|l| l.contains("] unexpected"))
        .unwrap_or_default()
        .to_string();
    if !line.starts_with("[FAIL")
        || !line.contains(&format!("runner user {user}"))
        || !line.contains("outside the runners' units")
        || !line.contains("stray.service")
    {
        return Err(format!(
            "doctor does not report a runner user's process outside its unit and an undeclared service:\n{doctor}"
        ));
    }
    must(
        "systemctl stop leak.service && runyard config set expected-services stray:test-only >/dev/null",
    )?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    let line = doctor
        .lines()
        .find(|l| l.contains("] unexpected"))
        .unwrap_or_default()
        .to_string();
    if line.contains("stray.service") || line.contains("outside the runners' units") {
        return Err(format!(
            "doctor still reports what was stopped or declared:\n{doctor}"
        ));
    }
    must("systemctl stop stray.service && runyard config set expected-services none >/dev/null")?;
    c.ok("doctor fails on a runner user's process outside the runners' units, reports an undeclared service as unknown, and not once it is declared with a reason (expected-services)");
    // stand-in releases: 2.340.0 stays up, 2.341.0 does not
    for (v, good) in [("2.340.0", true), ("2.341.0", false)] {
        must(&format!(
            "rm -rf /tmp/rt && mkdir -p /tmp/rt/bin && cd /tmp/rt && {} && printf '#!/bin/sh\\nrm -f .runner .credentials\\n' > config.sh && chmod 755 config.sh && mkdir -p /opt/runyard/dist && tar -czf /opt/runyard/dist/actions-runner-linux-x64-{v}.tar.gz -C /tmp/rt . && sha=$(sha256sum /opt/runyard/dist/actions-runner-linux-x64-{v}.tar.gz | cut -d' ' -f1) && printf '{{\"tag_name\": \"v{v}\", \"assets\": [{{\"name\": \"actions-runner-linux-x64-{v}.tar.gz\", \"digest\": \"sha256:%s\"}}]}}' $sha > /tmp/release-{v}.json",
            listener(v, good)
        ))?;
    }
    let (ok, out) = sh("runyard host runner-update --release /tmp/release-2.340.0.json")?;
    let rec = must(&format!("cat /etc/runyard/instances/{key}.json"))?;
    let have = must(&format!("cat {rd}/bin/VERSION; ls -a {rd}"))?;
    if !ok
        || !out.contains("tried out")
        || !rec.contains("\"runner_version\": \"2.340.0\"")
        || !have.starts_with("2.340.0")
        || !have.contains(".runner")
    {
        return Err(format!(
            "runner-update did not move the runner to 2.340.0:\n{out}\n{rec}\n{have}"
        ));
    }
    wait_for(&format!("{unit} is running again"), 30, &mut || {
        Ok(running()?.contains(&unit))
    })?;
    c.ok("runner-update checks a new actions/runner against GitHub's digest, swaps an idle runner's files as its user, tries it out and keeps the registration");
    let (ok, out) = sh("runyard host runner-update --release /tmp/release-2.341.0.json")?;
    let rec = must(&format!("cat /etc/runyard/instances/{key}.json"))?;
    let have = must(&format!("cat {rd}/bin/VERSION"))?;
    let bad = must("cat /var/lib/runyard/runner/bad")?;
    if ok
        || !out.contains("did not stay up")
        || !rec.contains("\"runner_version\": \"2.340.0\"")
        || have.trim() != "2.340.0"
        || !bad.contains("2.341.0")
    {
        return Err(format!(
            "a version that does not stay up was not rolled back:\n{out}\n{rec}\n{have}\n{bad}"
        ));
    }
    wait_for(&format!("{unit} runs its old files again"), 30, &mut || {
        Ok(running()?.contains(&unit))
    })?;
    let (_, again) = sh("runyard host runner-update --release /tmp/release-2.341.0.json")?;
    if !again.contains("staying on 2.340.0") {
        return Err(format!("a version that failed was tried again:\n{again}"));
    }
    c.ok("a version that does not stay up goes back to the old files, is marked bad and not tried again");
    // one job a start: a stand-in that, started with --once, "runs a job" and ends with 0, as
    // Runner.Listener run --once does after its job
    must(&format!(
        "printf '#!/bin/sh\\ncase \\\" $* \\\" in *\\\" --once \\\"*) ;; *) exec sleep infinity ;; esac\\nsleep 2\\necho job >> _diag/jobs.txt\\n' > {rd}/bin/Runner.Listener && chown {user}:{user} {rd}/bin/Runner.Listener && chmod 755 {rd}/bin/Runner.Listener && mkdir -p {rd}/_diag && chown {user}:{user} {rd}/_diag && rm -f {rd}/_diag/jobs.txt && systemctl restart {unit}"
    ))?;
    let jobs = || -> R<usize> {
        Ok(
            must(&format!("cat {rd}/_diag/jobs.txt 2>/dev/null || true"))?
                .lines()
                .count(),
        )
    };
    wait_for(
        "the runner to take a job, end, and be started again for the next",
        60,
        &mut || Ok(jobs()? >= 2),
    )?;
    if must(&format!("systemctl is-failed {unit} || true"))?.trim() == "failed" {
        return Err(format!("{unit} failed after its job ended"));
    }
    c.ok("a runner ends after its job and systemd starts it again through the seat check for the next one");
    must(
        "mkdir -p /var/lib/runyard/maintenance && echo 'draining since now' > /var/lib/runyard/maintenance/state",
    )?;
    wait_for(
        "the runner to end its job and stay down during the update",
        30,
        &mut || {
            Ok(
                must(&format!("systemctl is-active {unit} || true"))?.trim() == "inactive"
                    && sh(&format!("test -e /run/runyard-seats/wait.{unit}"))?.0,
            )
        },
    )?;
    let during = jobs()?;
    std::thread::sleep(std::time::Duration::from_secs(12));
    if jobs()? != during
        || must(&format!("systemctl is-active {unit} || true"))?.trim() != "inactive"
    {
        return Err(format!(
            "{unit} took another job during an update:\n{}",
            must(&format!("journalctl -u {unit} -n 20 --no-pager"))?
        ));
    }
    must("rm -f /var/lib/runyard/maintenance/state")?;
    wait_for(
        "runyard-master to start the runner again after the update",
        60,
        &mut || Ok(jobs()? > during),
    )?;
    c.ok("during an update a runner that ended after its job is not started again (it takes no next job); runyard-master starts it when the update is over");
    must(&format!("systemctl stop {unit}"))?;
    let (ok, out) = sh("runyard remove 'acme/Echo.jl#1' --purge --yes --unregister-later")?;
    if !ok {
        return Err(format!("remove failed:\n{out}"));
    }
    must("rm -rf /var/lib/runyard/runner /opt/runyard/dist/actions-runner-linux-x64-2.34*.tar.gz")?;
    Ok(())
}

/// A runner of an organization: its seat follows the queued jobs of the repositories its runner
/// group selects; a group open to other repositories is a fault; the hook refuses a job of a
/// public repository.
fn organization(c: &mut Check, mock: &Arc<Mutex<Mock>>) -> R<()> {
    let out = must(&format!("runyard host names {ORG} 1 --org"))?;
    let get = |k: &str| -> R<String> {
        out.lines()
            .find_map(|l| l.strip_prefix(&format!("{k} ")))
            .map(str::to_string)
            .ok_or(format!("runyard host names gave no {k}: {out}"))
    };
    let (key, unit, user) = (get("key")?, get("unit")?, get("user")?);
    let home = format!("/srv/runyard/{key}");
    must(&format!(
        "useradd --create-home --home-dir {home} --shell /bin/bash --user-group {user} && mkdir -p {home}/actions-runner/bin {home}/work && printf '#!/bin/sh\nexec sleep infinity\n' > {home}/actions-runner/bin/Runner.Listener && chmod 755 {home}/actions-runner/bin/Runner.Listener && printf '#!/bin/sh\nrm -f .runner .credentials\n' > {home}/actions-runner/config.sh && chmod 755 {home}/actions-runner/config.sh && printf '{{\"agentName\": \"h-1\", \"gitHubUrl\": \"https://github.com/{ORG}\"}}' > {home}/actions-runner/.runner && printf 'ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh\\nACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh\\n' > {home}/actions-runner/.env && chown -R {user}:{user} {home} && chmod 750 {home} && printf '{{\"instance\": \"{key}\", \"url\": \"https://github.com/{ORG}\", \"runner_name\": \"h-1\", \"labels\": \"\"}}\n' > /etc/runyard/instances/{key}.json && (umask 077; printf 'github_pat_%070d\\n' 8 > /etc/runyard/tokens/{ORG}; printf 'github_pat_%070d\\n' 7 > /etc/runyard/tokens/acme) && systemctl try-restart runyard-scout.service"
    ))?;
    let (ok, started) = sh(&format!("runyard start '{ORG}#1'"))?;
    if !ok {
        return Err(format!("runyard start {ORG}#1 failed:\n{started}"));
    }
    wait_for(&format!("{unit} is running"), 60, &mut || {
        Ok(running()?.contains(&unit))
    })?;
    if let Ok(mut m) = mock.lock() {
        m.queued.insert(format!("{ORG}/{ORG_REPO}"), 1);
    }
    wait_for(
        "status counts the organization's queued job",
        // after the missing token, runyard-scout asks again after 60 s
        90,
        &mut || Ok(must("runyard status")?.contains(&format!("{ORG} (organization) 1 queued"))),
    )
    .map_err(|e| {
        let seen =
            must("runyard status; cat /run/runyard-scout/out/demand.json").unwrap_or_default();
        format!("{e}\n{seen}")
    })?;
    c.ok("an organization runner: the jobs queued in the repositories of its runner group count for its seat");
    if let Ok(mut m) = mock.lock() {
        m.queued.clear();
        m.group_open = true;
    }
    wait_for("status names the open runner group", 40, &mut || {
        Ok(must("runyard status")?.lines().any(|l| {
            l.trim_start_matches([' ', 'X', '✗'])
                .starts_with("organization runners:")
                && l.contains("open to all repositories")
        }))
    })?;
    let (_, doctor) = sh("runyard doctor --plain --offline")?;
    if !doctor
        .lines()
        .any(|l| l.starts_with("[FAIL   ] seats") && l.contains("allows public repositories"))
    {
        return Err(format!("doctor does not fail on the open group:\n{doctor}"));
    }
    c.ok("a runner group open to other or public repositories: status and doctor report it as a fault");
    if let Ok(mut m) = mock.lock() {
        m.group_open = false;
    }
    let (ok, out) = sh(&format!(
        "cd {home} && printf '{{\"repository\": {{\"full_name\": \"{ORG}/open\", \"private\": false}}}}' > /tmp/public.json && chmod 644 /tmp/public.json && runuser -u {user} -- env -i HOME={home} PATH=/usr/bin:/bin GITHUB_REPOSITORY={ORG}/open GITHUB_EVENT_NAME=push GITHUB_EVENT_PATH=/tmp/public.json GITHUB_JOB=t GITHUB_RUN_ID=2 /usr/local/bin/runyard hook job-started 2>&1"
    ))?;
    if ok || !out.contains("the repository is public") {
        return Err(format!("the hook ran a job of a public repository:\n{out}"));
    }
    c.ok("the job-started hook refuses a job of a public repository, with the reason");
    Ok(())
}

/// install-cli.sh --prebuilt: a release's program, delivered by `runyard update --host`, is
/// checked on the host and installed without building; anything that does not check out changes
/// nothing; a checkout at a release is never built.
fn prebuilt(c: &mut Check, root: &Path) -> R<()> {
    let name = "runyard-v9.8.7-x86_64-unknown-linux-musl";
    must("rm -rf /root/rsrc /root/inc /root/stage && mkdir -p /root/rsrc/src /root/inc")?;
    let (ok, out) = docker(&[
        "cp",
        &root.join("host").to_string_lossy(),
        &format!("{NAME}:/root/rsrc/host"),
    ])?;
    if !ok {
        return Err(format!("docker cp host/: {out}"));
    }
    let g = "git -c user.name=t -c user.email=t@example.invalid";
    must(&format!(
        "cd /root/rsrc && echo one > src/lib.rs && touch build.rs Cargo.toml Cargo.lock \
         && {g} init -q -b main . && {g} add -A && {g} commit -qm one && {g} tag v9.8.7 \
         && {g} checkout -q --detach v9.8.7"
    ))?;
    let head = must("git -C /root/rsrc rev-parse --short=7 HEAD")?
        .trim()
        .to_string();
    let full = must("git -C /root/rsrc rev-parse HEAD")?.trim().to_string();
    let pack_as = |name: &str, tag: &str, says: &str, dir: &str| -> R<()> {
        must(&format!(
            "rm -rf /root/stage {dir} && mkdir -p /root/stage/{name} {dir} \
             && printf '#!/bin/sh\\necho \"{says}\"\\n' > /root/stage/{name}/runyard && chmod 755 /root/stage/{name}/runyard \
             && tar -C /root/stage -czf {dir}/{name}.tar.gz {name} \
             && (cd {dir} && sha256sum {name}.tar.gz > SHA256SUMS) && echo {tag} > {dir}/tag"
        ))
        .map(|_| ())
    };
    let pack = |says: &str, dir: &str| pack_as(name, "v9.8.7", says, dir);
    let before = || sh("sha256sum /opt/runyard/build/runyard 2>/dev/null").map(|r| r.1);
    let install = |dir: &str| {
        sh(&format!(
            "bash /root/rsrc/host/install-cli.sh --prebuilt {dir} 2>&1"
        ))
    };

    // a wrong SHA-256
    pack(&format!("runyard 9.8.7 ({head})"), "/root/inc")?;
    must(&format!(
        "sed -i 's/^[0-9a-f]\\{{64\\}}/{}/' /root/inc/SHA256SUMS",
        "0".repeat(64)
    ))?;
    let was = before()?;
    let (ok, out) = install("/root/inc")?;
    if ok || !out.contains("does not match SHA256SUMS") || before()? != was {
        return Err(format!(
            "an archive that does not match SHA256SUMS was installed:\n{out}"
        ));
    }
    c.ok("a release archive that does not match SHA256SUMS is refused; nothing is changed");

    // a program that is not the release of the checkout's commit
    pack("runyard 9.8.7 (0000000)", "/root/inc")?;
    let (ok, out) = install("/root/inc")?;
    if ok || !out.contains("expected 'runyard 9.8.7") || before()? != was {
        return Err(format!("a program of another commit was installed:\n{out}"));
    }
    c.ok("a release program that does not report the checkout's commit is refused");

    // the release
    pack(&format!("runyard 9.8.7 ({head})"), "/root/inc")?;
    let (ok, out) = install("/root/inc")?;
    let v = must("/opt/runyard/build/runyard --version")?;
    let tag = must("cat /opt/runyard/build/release-tag")?;
    let gone = !sh("test -e /root/inc")?.0;
    if !ok
        || !out.trim_end().ends_with("/opt/runyard/build/runyard")
        || v.trim() != format!("runyard 9.8.7 ({head})")
        || tag.trim() != "v9.8.7"
        || !gone
    {
        return Err(format!(
            "the release was not installed as delivered:\n{out}\n{v}"
        ));
    }
    c.ok("a delivered release is checked and installed without building; the delivery is removed");

    // the development build of the checkout's commit (runyard update --host from a dev build)
    let dev = format!("runyard-dev-{full}-x86_64-unknown-linux-musl");
    let dev_tag = format!("dev@{full}");
    let was = before()?;
    pack_as(
        &dev,
        &dev_tag,
        &format!("runyard 9.8.8 ({head})"),
        "/root/inc",
    )?;
    let (ok, out) = install("/root/inc")?;
    if ok || !out.contains("expected a development build") || before()? != was {
        return Err(format!(
            "a release build was installed as a development build:\n{out}"
        ));
    }
    let other = format!("dev@{}", "0".repeat(40));
    pack_as(
        &dev,
        &other,
        &format!("runyard 9.8.8-DEV ({head}, dev build)"),
        "/root/inc",
    )?;
    let (ok, out) = install("/root/inc")?;
    if ok || !out.contains("not at 0000000") || before()? != was {
        return Err(format!(
            "a development build of another commit was installed:\n{out}"
        ));
    }
    pack_as(
        &dev,
        &dev_tag,
        &format!("runyard 9.8.8-DEV ({head}, dev build)"),
        "/root/inc",
    )?;
    let (ok, out) = install("/root/inc")?;
    let v = must("/opt/runyard/build/runyard --version")?;
    let tag = must("cat /opt/runyard/build/release-tag")?;
    if !ok
        || v.trim() != format!("runyard 9.8.8-DEV ({head}, dev build)")
        || tag.trim() != dev_tag
        || !out.contains("development build")
    {
        return Err(format!(
            "the development build was not installed as delivered:\n{out}\n{v}"
        ));
    }
    c.ok("a delivered development build (dev@<commit>) is installed only at that commit and only if it says it is a development build of it; nothing is built");

    // a checkout at a release whose program was not delivered is not built
    must("echo two > /root/rsrc/src/lib.rs")?;
    let (ok, out) = sh("bash /root/rsrc/host/install-cli.sh 2>&1")?;
    if ok || !out.contains("whose program was not delivered") {
        return Err(format!("a checkout at a release was built:\n{out}"));
    }
    c.ok("a checkout at a release is never built on the host");
    Ok(())
}

/// What a job inside its own network sees (job-network = isolated, the default), written by the stand-in
/// listener to isolated.txt: the host's localhost services and the gateway's other ports are out
/// of reach, the job's own localhost server and DNS through the gateway work, and a denied
/// address is refused at once (not left to time out).
const ISOLATED_PY: &str = r#"import socket, time
def tcp(h, p):
    s = socket.socket(); s.settimeout(4)
    try:
        s.connect((h, p)); return "open"
    except OSError as e:
        return "closed:%s" % (e.errno,)
print("host-localhost", tcp("127.0.0.1", 2222))
print("gateway-other", tcp("10.237.0.1", 2223))
t = time.monotonic(); r = tcp("192.168.77.1", 80)
print("lan", r, "fast" if time.monotonic() - t < 2 else "slow")
own = socket.socket(); own.bind(("127.0.0.1", 0)); own.listen()
print("own-localhost", tcp("127.0.0.1", own.getsockname()[1]))
ns = [l.split()[1] for l in open("/etc/resolv.conf") if l.startswith("nameserver")][0]
print("nameserver", ns)
q = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x09localhost\x00\x00\x01\x00\x01"
u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.settimeout(4)
try:
    u.sendto(q, (ns, 53)); a = u.recv(512)
    print("dns", "answer" if a[6:8] != b"\x00\x00" else "no-answer")
except OSError as e:
    print("dns", "failed:%s" % (e,))
"#;

fn isolated(c: &mut Check, unit: &str, rd: &str) -> R<()> {
    // services of the host: one on its localhost, one on every address (the gateway too)
    must(
        "systemd-run --quiet --unit=host-local python3 -m http.server --bind 127.0.0.1 2222 && systemd-run --quiet --unit=host-any python3 -m http.server --bind 0.0.0.0 2223",
    )?;
    must(&format!(
        "cat > {rd}/isolated.py <<'PY'\n{ISOLATED_PY}PY\nchmod 755 {rd}/isolated.py"
    ))?;
    // as on a host that did not forward before runyard (a container may forward already)
    must("rm -f /var/lib/runyard/netns-router && sysctl -q -w net.ipv4.ip_forward=0")?;
    // the setting is not named: isolated is the default
    must(
        "sed -i '/^RUNYARD_JOB_NETWORK=/d' /etc/runyard/runyard.conf && runyard config list | grep -q '^job-network  *isolated  *(default)' && RUNYARD_TESTING=1 RUNYARD_NETCHECK_CONNECT=none /root/runyard host network-check",
    )?;
    must(&format!(
        "rm -f {rd}/_diag/probe.txt {rd}/_diag/isolated.txt && systemctl restart {unit}"
    ))?;
    wait_for("the job's checks in its own network", 40, &mut || {
        Ok(sh(&format!("test -s {rd}/_diag/isolated.txt"))?.0)
    })?;
    let seen = must(&format!("cat {rd}/_diag/isolated.txt"))?;
    let has = |l: &str| seen.lines().any(|x| x.trim() == l);
    if !seen.contains("host-localhost closed")
        || !seen.contains("gateway-other closed")
        || !has("own-localhost open")
    {
        return Err(format!(
            "with job-network isolated, a job reaches the host's own services, or not its own:\n{seen}"
        ));
    }
    c.ok("job-network isolated: a job's localhost is its own (its own server answers, the host's does not), and the gateway answers nothing but DNS");
    if !(seen.contains("lan closed") && seen.contains(" fast")) {
        return Err(format!(
            "with job-network isolated, a denied address is not refused at once:\n{seen}"
        ));
    }
    let key = unit
        .strip_prefix("runyard-runner@")
        .and_then(|u| u.strip_suffix(".service"))
        .unwrap_or_default();
    wait_for(
        "runyard-master records what the job's network refused",
        20,
        &mut || {
            Ok(sh(&format!(
                "grep -qx 192.168.77.1:80 /run/runyard-netns/refused.{key}"
            ))?
            .0)
        },
    )?;
    c.ok("job-network isolated: a connection to a denied address fails at once, and runyard records it for the job's log");
    if has("dns answer") && has("nameserver 10.237.0.1") {
        c.ok("job-network isolated: a job resolves names through the DNS stub on its gateway");
    } else if sh("systemctl is-active --quiet systemd-resolved")?.0 {
        return Err(format!(
            "with job-network isolated, a job cannot resolve names:\n{seen}"
        ));
    } else {
        c.not_here(
            "a job resolves names through the gateway: this container runs no systemd-resolved",
        );
    }
    // a host that did not forward before runyard: the host's table drops what is not the
    // runners', unless Docker (installed later) forwards for its own networks
    let final_drop = || -> R<bool> {
        Ok(must("cat /run/runyard-netns/host.nft")?.contains("\t\tcounter drop\n\t}"))
    };
    if must("cat /var/lib/runyard/netns-router")?.trim() == "no" {
        if !final_drop()? {
            return Err("job-network isolated on a host that did not forward: the host's table forwards what is not the runners'".into());
        }
        must(
            "printf '[Service]\nExecStart=/bin/true\n[Install]\nWantedBy=multi-user.target\n' > /etc/systemd/system/docker.service && systemctl daemon-reload && systemctl enable --quiet docker.service",
        )?;
        let net = sh(
            "RUNYARD_TESTING=1 RUNYARD_NETCHECK_CONNECT=none /root/runyard host network-check >/dev/null",
        );
        let dropped = final_drop();
        must(
            "systemctl disable --quiet docker.service && rm -f /etc/systemd/system/docker.service && systemctl daemon-reload",
        )?;
        if !net?.0 {
            return Err("host network-check failed with Docker set to start".into());
        }
        if dropped? {
            return Err("job-network isolated with Docker set to start: the host's table drops what Docker forwards".into());
        }
        must(
            "RUNYARD_TESTING=1 RUNYARD_NETCHECK_CONNECT=none /root/runyard host network-check >/dev/null",
        )?;
        c.ok("job-network isolated on a host that did not forward: the host's table forwards only the runners' traffic, and leaves what Docker forwards alone once Docker is set to start");
    } else {
        c.not_here("the host's table on a host that did not forward before runyard: this container forwarded already");
    }
    // back to the host's network: the runner's next start is on it, and the bridge goes
    must(
        "runyard config set job-network shared >/dev/null && RUNYARD_TESTING=1 RUNYARD_NETCHECK_CONNECT=none /root/runyard host network-check >/dev/null",
    )?;
    must(&format!(
        "rm -f {rd}/isolated.py {rd}/_diag/isolated.txt {rd}/_diag/probe.txt && systemctl restart {unit}"
    ))?;
    wait_for("the runner's namespace goes", 20, &mut || {
        Ok(!sh(&format!("test -e /run/netns/ry-{key}"))?.0)
    })?;
    must(
        "RUNYARD_TESTING=1 RUNYARD_NETCHECK_CONNECT=none /root/runyard host network-check >/dev/null",
    )?;
    if sh("ip link show dev ry0")?.0 || sh("nft list table inet runyard")?.0 {
        return Err("job-network shared again, but the bridge or the table stayed".into());
    }
    must("systemctl stop host-local host-any")?;
    c.not_here("jobs in their own networks get out to the internet through NAT: this container has no way out (cargo xtask netns-test on a CI runner and a real host show it)");
    c.ok("job-network shared again: the runner starts on the host's network, and the bridge and the table go");
    Ok(())
}
