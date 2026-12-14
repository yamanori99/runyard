//! Demand: which repositories have jobs queued for this host's runners, so that seats go where
//! work waits (runyard-master, master.rs, and the seat queue, seats.rs).
//!
//! Every POLL seconds (15) runyard-scout asks GitHub, for each repository with runners here, for
//! its queued and in-progress workflow runs and their queued jobs, and counts the jobs that this
//! host's runners of that repository could take (their labels are all among the runners'). The
//! answer goes to /run/runyard-scout/demand.json, which the seat queue and `status` read.
//!
//! GitHub needs a token to show a private repository's runs. Only a read token is kept on the
//! host: a fine-grained personal access token with read access to Actions and Metadata of the
//! owner's repositories, in /etc/runyard/tokens/<owner> (root only, mode 0600). Without a
//! token for every owner, or when GitHub cannot be asked (network, an expired token, the rate
//! limit), runyard-master falls back to turns: an idle runner gives its seat up after 30 s. Nothing
//! here can cut a job: seats move only by the safe stop of drain.rs.
//!
//! The token never appears on a command line: curl reads the request, header included, from its
//! standard input (`--config -`).

use crate::sys::Conf;
use runyard_scheduler::fresh::Fresh;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Why GitHub could not be asked. Each kind says what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    NoToken {
        owner: String,
    },
    BadTokenFile {
        owner: String,
        why: String,
    },
    Unreachable(String),
    /// 401: the token is wrong or expired.
    Rejected {
        owner: String,
    },
    /// 403 or 404 without a rate limit: the token does not cover this repository.
    NoAccess {
        path: String,
        status: u16,
    },
    RateLimited,
    Http {
        path: String,
        status: u16,
    },
    BadReply(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::NoToken { owner } => write!(
                f,
                "no read token for {owner} (add one with: runyard token set {owner} --host <host>)"
            ),
            ApiError::BadTokenFile { owner, why } => {
                write!(f, "the read token for {owner} cannot be used: {why}")
            }
            ApiError::Unreachable(e) => write!(f, "could not reach api.github.com ({e})"),
            ApiError::Rejected { owner } => write!(
                f,
                "GitHub rejected the read token for {owner} (expired or revoked? set a new one with: runyard token set {owner} --host <host>)"
            ),
            ApiError::NoAccess { path, status } => write!(
                f,
                "GitHub answered {status} for {path}: the read token does not cover this repository (give it Actions: read and Metadata: read on it)"
            ),
            ApiError::RateLimited => write!(f, "GitHub's rate limit for the read token is used up"),
            ApiError::Http { path, status } => {
                write!(f, "GitHub answered HTTP {status} for {path}")
            }
            ApiError::BadReply(e) => write!(f, "GitHub's answer could not be read ({e})"),
        }
    }
}

/// GET requests to the GitHub REST API on behalf of an owner's read token. Tests put a stand-in
/// behind this.
pub trait Api {
    fn get(&self, owner: &str, path: &str) -> Result<serde_json::Value, ApiError>;
}

pub fn tokens_dir() -> PathBuf {
    PathBuf::from(
        crate::host::test_env("RUNYARD_TOKENS").unwrap_or_else(|| "/etc/runyard/tokens".into()),
    )
}

/// The name of the credential that runyard-scout.service loads from tokens_dir()
/// (`LoadCredential=tokens:/etc/runyard/tokens`): systemd names each file `tokens_<owner>`.
pub const CREDENTIAL: &str = "tokens";

/// Where the tokens are read here: the credentials systemd gave this process (runyard-scout,
/// which runs as a user of its own and cannot read /etc/runyard/tokens), else tokens_dir().
pub fn token_source() -> PathBuf {
    credentials().unwrap_or_else(tokens_dir)
}

fn credentials() -> Option<PathBuf> {
    std::env::var_os("CREDENTIALS_DIRECTORY")
        .filter(|c| !c.is_empty())
        .map(PathBuf::from)
}

/// `dir` is the credentials directory: its files are `tokens_<owner>`, placed by systemd.
fn is_credentials(dir: &Path) -> bool {
    credentials().is_some_and(|c| c == dir)
}

/// An owner name as GitHub allows it (letters, digits, single dashes): safe as a file name.
pub fn valid_owner(o: &str) -> bool {
    !o.is_empty()
        && o.len() <= 39
        && !o.starts_with('-')
        && !o.ends_with('-')
        && !o.contains("--")
        && o.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A personal access token's shape (classic ghp_..., fine-grained github_pat_...).
pub fn looks_like_pat(t: &str) -> bool {
    (40..=255).contains(&t.len()) && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Read the owner's token: a regular root-owned file that no one else can read (or the
/// credential systemd placed for this process, readable by it alone).
pub fn read_token(dir: &Path, owner: &str) -> Result<String, ApiError> {
    if !valid_owner(owner) {
        return Err(ApiError::BadTokenFile {
            owner: owner.into(),
            why: "not a GitHub owner name".into(),
        });
    }
    let cred = is_credentials(dir);
    let path = if cred {
        dir.join(format!("{CREDENTIAL}_{owner}"))
    } else {
        dir.join(owner)
    };
    let bad = |why: String| ApiError::BadTokenFile {
        owner: owner.into(),
        why,
    };
    let m = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ApiError::NoToken {
                owner: owner.into(),
            });
        }
        Err(e) => return Err(bad(format!("{}: {e}", path.display()))),
    };
    if !m.file_type().is_file() {
        return Err(bad(format!("{} is not a regular file", path.display())));
    }
    if !cred && !crate::host::testing() && m.uid() != 0 {
        return Err(bad(format!("{} is not owned by root", path.display())));
    }
    if !cred && m.mode() & 0o077 != 0 {
        return Err(bad(format!(
            "{} can be read by others (mode {:o}); it must be 0600",
            path.display(),
            m.mode() & 0o777
        )));
    }
    let t = crate::instance::read_untrusted(&path, 4096)
        .map_err(|e| bad(format!("{}: {e}", path.display())))?;
    let t = t.trim();
    if looks_like_pat(t) {
        Ok(t.to_string())
    } else {
        Err(bad(format!(
            "{} does not hold a personal access token",
            path.display()
        )))
    }
}

/// The API through curl, with the token from tokens_dir().
pub struct Curl {
    pub dir: PathBuf,
    /// No request is started after this: the rest of a look waits for the next one (each request
    /// takes at most 10 s, so a look ends by the deadline plus 10 s; runyard-scout's watchdog).
    pub until: Option<std::time::Instant>,
}

/// A path for the API: only the characters our requests use, so it is safe in curl's config.
fn safe_path(p: &str) -> bool {
    p.starts_with('/')
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-?=&,".contains(c))
}

impl Api for Curl {
    fn get(&self, owner: &str, path: &str) -> Result<serde_json::Value, ApiError> {
        if !safe_path(path) {
            return Err(ApiError::BadReply(format!("refusing the path {path}")));
        }
        if self.until.is_some_and(|t| std::time::Instant::now() >= t) {
            return Err(ApiError::Unreachable(
                "GitHub answered too slowly for this look; the rest is asked at the next".into(),
            ));
        }
        let token = read_token(&self.dir, owner)?;
        let base = crate::host::test_env("RUNYARD_GITHUB_API")
            .unwrap_or_else(|| "https://api.github.com".into());
        let config = format!(
            "silent\nshow-error\nconnect-timeout = 5\nmax-time = 10\nheader = \"Authorization: Bearer {token}\"\nheader = \"Accept: application/vnd.github+json\"\nheader = \"X-GitHub-Api-Version: 2022-11-28\"\nurl = \"{base}{path}\"\nwrite-out = \"\\n{EXPIRY_MARK}%header{{github-authentication-token-expiration}}\\n%{{http_code}}\"\n"
        );
        let mut child = Command::new("curl")
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ApiError::Unreachable(format!("cannot run curl: {e}")))?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(config.as_bytes())
                .map_err(|e| ApiError::Unreachable(format!("curl: {e}")))?;
        }
        let o = child
            .wait_with_output()
            .map_err(|e| ApiError::Unreachable(format!("curl: {e}")))?;
        let out = String::from_utf8_lossy(&o.stdout);
        let (rest, code) = out.rsplit_once('\n').unwrap_or(("", &out));
        let status: u16 = code.trim().parse().unwrap_or(0);
        let (body, expiry) = match rest.rsplit_once(&format!("\n{EXPIRY_MARK}")) {
            Some((b, e)) => (b, Some(e.trim())),
            None => (rest, None),
        };
        if status == 200
            && let Some(e) = expiry
        {
            note_expiry(&expiry_dir(), owner, e);
        }
        if !o.status.success() || status == 0 {
            let err = String::from_utf8_lossy(&o.stderr);
            return Err(ApiError::Unreachable(
                err.lines().next().unwrap_or("no answer").trim().to_string(),
            ));
        }
        classify(owner, path, status, body)
    }
}

/// Precedes the token's expiry (a response header) in curl's output.
const EXPIRY_MARK: &str = "runyard-token-expiry:";

/// When each owner's read token expires, as GitHub says with every answer (unix seconds; the
/// header is absent for a token without an expiry).
pub fn expiry_dir() -> PathBuf {
    crate::host::scout::dir().join("token-expiry")
}

/// Keep what GitHub said of the owner's token: the time, or nothing for a token that does not
/// expire.
pub fn note_expiry(dir: &Path, owner: &str, header: &str) {
    if !valid_owner(owner) {
        return;
    }
    let path = dir.join(owner);
    match parse_expiry(header) {
        Some(t) => {
            if fs::read_to_string(&path).ok().as_deref().map(str::trim) != Some(&t.to_string()) {
                let _ = crate::host::mkdir_mode(dir, 0o755);
                let _ = crate::host::write_atomic(&path, format!("{t}\n").as_bytes(), 0o644);
            }
        }
        None if header.is_empty() => {
            let _ = fs::remove_file(&path);
        }
        None => {}
    }
}

/// The tokens that expire, as (owner, unix seconds), soonest first.
pub fn expiries(dir: &Path) -> Vec<(String, i64)> {
    let mut v: Vec<(String, i64)> = fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    let o = e.file_name().to_string_lossy().to_string();
                    let t = fs::read_to_string(e.path()).ok()?.trim().parse().ok()?;
                    valid_owner(&o).then_some((o, t))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    v
}

/// GitHub's `github-authentication-token-expiration`: "2026-12-31 09:00:00 UTC" (or with an
/// offset such as "+0900" in place of UTC).
pub fn parse_expiry(h: &str) -> Option<i64> {
    let mut w = h.split_whitespace();
    let (date, time, zone) = (w.next()?, w.next()?, w.next().unwrap_or("UTC"));
    let d: Vec<i64> = date
        .split('-')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    let t: Vec<i64> = time
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    let [y, m, dd] = <[i64; 3]>::try_from(d).ok()?;
    let [hh, mm, ss] = <[i64; 3]>::try_from(t).ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&dd) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let offset = match zone {
        "UTC" | "GMT" | "Z" => 0,
        z if z.len() == 5 && (z.starts_with('+') || z.starts_with('-')) => {
            let n: i64 = z.get(1..)?.parse().ok()?;
            let secs = (n / 100) * 3600 + (n % 100) * 60;
            if z.starts_with('-') { -secs } else { secs }
        }
        _ => return None,
    };
    Some(days_from_civil(y, m, dd) * 86400 + hh * 3600 + mm * 60 + ss - offset)
}

/// (year, month, day) to days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// For doctor and status: tokens that expire within 14 days or have expired, said in words, and
/// whether any has expired.
pub fn expiry_summary(dir: &Path, now: i64) -> Option<(String, bool)> {
    let soon: Vec<String> = expiries(dir)
        .into_iter()
        .filter(|(_, t)| t - now < 14 * 86400)
        .map(|(o, t)| {
            if t <= now {
                format!("{o}'s expired")
            } else {
                format!("{o}'s expires in {} day(s)", (t - now + 86399) / 86400)
            }
        })
        .collect();
    if soon.is_empty() {
        return None;
    }
    let gone = expiries(dir).iter().any(|(_, t)| *t <= now);
    Some((
        format!(
            "read token: {}; create a new one and run `runyard token set OWNER --host <host>` (until then seats go by turns)",
            soon.join(", ")
        ),
        gone,
    ))
}

/// An HTTP answer as a value or the error it means.
pub fn classify(
    owner: &str,
    path: &str,
    status: u16,
    body: &str,
) -> Result<serde_json::Value, ApiError> {
    match status {
        200 => serde_json::from_str(body).map_err(|e| ApiError::BadReply(e.to_string())),
        401 => Err(ApiError::Rejected {
            owner: owner.into(),
        }),
        403 | 429 if body.to_ascii_lowercase().contains("rate limit") => Err(ApiError::RateLimited),
        429 => Err(ApiError::RateLimited),
        403 | 404 => Err(ApiError::NoAccess {
            path: path.into(),
            status,
        }),
        s => Err(ApiError::Http {
            path: path.into(),
            status: s,
        }),
    }
}

/// A repository with runners on this host, and the labels its runners have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub owner: String,
    /// Empty for an organization's runners: they serve the repositories its runner group
    /// selects (asked of GitHub, GroupCache).
    pub repo: String,
    /// Lowercase labels the runners carry (self-hosted, linux, x64 and the configured ones).
    pub labels: BTreeSet<String>,
}

pub use runyard_scheduler::Need;

/// Can runners with `have` take a job that asks for `want`? A self-hosted job only, with every
/// label it asks for among the runners' (GitHub's rule, case-insensitive).
pub fn takes(have: &BTreeSet<String>, want: &[String]) -> bool {
    let want: Vec<String> = want.iter().map(|l| l.to_ascii_lowercase()).collect();
    want.iter().any(|l| l == "self-hosted") && want.iter().all(|l| have.contains(l))
}

/// Seconds since the Unix epoch of a GitHub time such as 2026-12-11T16:47:24Z.
pub fn epoch_of(t: &str) -> Option<i64> {
    let t = t.strip_suffix('Z')?;
    let (d, h) = t.split_once('T')?;
    let mut dp = d.split('-').map(|x| x.parse::<i64>());
    let (y, m, day) = (dp.next()?.ok()?, dp.next()?.ok()?, dp.next()?.ok()?);
    let mut hp = h
        .split(':')
        .map(|x| x.split('.').next().unwrap_or(x).parse::<i64>());
    let (hh, mm, ss) = (hp.next()?.ok()?, hp.next()?.ok()?, hp.next()?.ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // days from civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

pub fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// At most this many runs are looked into per repository and look (the newest first).
const RUNS_PER_REPO: usize = 10;

/// Ask GitHub what waits for one repository's runners.
pub fn need_of(api: &dyn Api, s: &Served, now: i64) -> Result<Need, ApiError> {
    let mut runs: Vec<u64> = vec![];
    for status in ["queued", "in_progress"] {
        let v = api.get(
            &s.owner,
            &format!(
                "/repos/{}/{}/actions/runs?status={status}&per_page={RUNS_PER_REPO}",
                s.owner, s.repo
            ),
        )?;
        let list = v
            .get("workflow_runs")
            .and_then(|x| x.as_array())
            .ok_or_else(|| ApiError::BadReply("no workflow_runs".into()))?;
        runs.extend(
            list.iter()
                .filter_map(|r| r.get("id").and_then(|i| i.as_u64())),
        );
    }
    runs.sort_unstable();
    runs.dedup();
    let mut need = Need::default();
    for id in runs.iter().rev().take(RUNS_PER_REPO) {
        let v = api.get(
            &s.owner,
            &format!(
                "/repos/{}/{}/actions/runs/{id}/jobs?filter=latest&per_page=100",
                s.owner, s.repo
            ),
        )?;
        let jobs = v
            .get("jobs")
            .and_then(|x| x.as_array())
            .ok_or_else(|| ApiError::BadReply("no jobs".into()))?;
        for j in jobs {
            if j.get("status").and_then(|x| x.as_str()) != Some("queued") {
                continue;
            }
            let labels: Vec<String> = j
                .get("labels")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|l| l.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if takes(&s.labels, &labels) {
                need.queued += 1;
                if let Some(n) = j.get("name").and_then(|x| x.as_str()) {
                    need.names.push(n.to_string());
                }
                let waited = j
                    .get("created_at")
                    .and_then(|x| x.as_str())
                    .and_then(epoch_of)
                    .map(|t| now.saturating_sub(t).max(0) as u64);
                if let Some(w) = waited {
                    need.oldest = need.oldest.max(w);
                }
                if let Some(u) = j.get("html_url").and_then(|x| x.as_str()) {
                    need.jobs.push(runyard_scheduler::seats::Queued {
                        url: u.to_string(),
                        waited: waited.unwrap_or(0),
                    });
                }
            } else if labels.iter().any(|l| l.eq_ignore_ascii_case("self-hosted")) {
                need.other_labels += 1;
            }
        }
    }
    Ok(need)
}

/// What runyard-scout last learned, for the seat queue and status.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct State {
    /// Unix time of the look.
    pub at: i64,
    /// Need per runner group (seats::group), when every repository could be asked.
    pub groups: BTreeMap<String, Need>,
    /// owner/repo per runner group, for status.
    #[serde(default)]
    pub repos: BTreeMap<String, String>,
    /// Why the demand is unknown and seats go by turns, if so.
    #[serde(default)]
    pub fallback: Option<String>,
    /// Private repositories of an owner with a read token here that have no runner on this host
    /// but jobs queued that these runners could take (owner/repo -> need). `runyard sync` on the
    /// administrator's machine adds runners for them; the host only tells.
    #[serde(default)]
    pub unserved: BTreeMap<String, Need>,
    /// Unix time of the last look for them (they are looked for less often, UNSERVED_SECS).
    #[serde(default)]
    pub unserved_at: i64,
    /// Why that look failed, if it did (it never changes how seats are given).
    #[serde(default)]
    pub unserved_error: Option<String>,
    /// Organizations whose runner group lets more than their selected private repositories use
    /// the runners (organization -> what is wrong).
    #[serde(default)]
    pub org_problems: BTreeMap<String, String>,
    /// Runner groups whose repository GitHub says is public now (group -> owner/repo): their
    /// runners get no seat (a repository can be made public after its runners were registered).
    #[serde(default)]
    pub public: BTreeMap<String, String>,
    /// Unix time of the last look at the repositories' visibility (PUBLIC_SECS).
    #[serde(default)]
    pub public_at: i64,
    /// When each group's answer was had (Unix time), where it is older than `at`: GitHub did not
    /// answer for it in this look, and its last answer is kept while it is fresh.
    #[serde(default)]
    pub group_at: BTreeMap<String, i64>,
    /// Why a group's answer is an older one (group -> error).
    #[serde(default)]
    pub late: BTreeMap<String, String>,
}

/// A look older than this is not used: seats go by turns again.
pub const FRESH_SECS: i64 = 90;

impl State {
    /// The demand per group, if it is known and fresh: the only way the seats get a demand to
    /// decide on (runyard_scheduler::fresh::Fresh).
    pub fn fresh(&self, now: i64) -> Option<Fresh<BTreeMap<String, Need>>> {
        if self.fallback.is_some() || now < self.at - 5 {
            return None;
        }
        // as old as its oldest answer: one late repository makes the whole demand stale only
        // once its own last answer is
        let oldest = self
            .groups
            .keys()
            .map(|g| self.group_at.get(g).copied().unwrap_or(self.at))
            .min()
            .unwrap_or(self.at);
        let age = u64::try_from(now - oldest).unwrap_or(0);
        runyard_scheduler::fresh::classify(Some((self.groups.clone(), age)), FRESH_SECS as u64)
            .fresh()
    }
}

pub fn state_path() -> PathBuf {
    crate::host::scout::dir().join("demand.json")
}

pub fn load(path: &Path) -> Option<State> {
    let t = fs::read_to_string(path).ok()?;
    serde_json::from_str(&t).ok()
}

pub fn save(path: &Path, s: &State) {
    if let Ok(t) = serde_json::to_string_pretty(s) {
        let _ = crate::host::write_atomic(path, format!("{t}\n").as_bytes(), 0o644);
    }
}

/// The lowercase labels every runner here carries: GitHub's own and the configured ones.
pub fn base_labels(conf: &Conf) -> BTreeSet<String> {
    let mut base: BTreeSet<String> = ["self-hosted", "linux", "x64"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    base.extend(
        crate::host::runner::instances::base_labels(conf)
            .split(',')
            .filter(|l| !l.is_empty())
            .map(|l| l.to_ascii_lowercase()),
    );
    base
}

/// The repositories with runners on this host, by runner group, from the root-owned records
/// written at registration (/etc/runyard/instances/<instance>.unit and .json).
pub fn served(records: &Path, conf: &Conf) -> BTreeMap<String, Served> {
    let base = base_labels(conf);
    let mut out: BTreeMap<String, Served> = BTreeMap::new();
    let Ok(rd) = fs::read_dir(records) else {
        return out;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_suffix(".unit")
                .map(String::from)
        })
        .collect();
    names.sort();
    for inst in names {
        let Some(unit) =
            crate::instance::read_untrusted(&records.join(format!("{inst}.unit")), 512)
                .ok()
                .and_then(|t| t.lines().next().map(|l| l.trim().to_string()))
                .filter(|u| crate::instance::valid_unit(u))
        else {
            continue;
        };
        let Some(rec) =
            crate::instance::read_untrusted(&records.join(format!("{inst}.json")), 65536)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        else {
            continue;
        };
        let Some((owner, repo)) = rec.get("url").and_then(|u| u.as_str()).and_then(|u| {
            match crate::target::Target::from_url(u)? {
                crate::target::Target::Repo { owner, repo } => Some((owner, repo)),
                crate::target::Target::Org { org } => Some((org, String::new())),
            }
        }) else {
            continue;
        };
        let mut labels = base.clone();
        labels.insert(inst.to_ascii_lowercase());
        if let Some(l) = rec.get("labels").and_then(|x| x.as_str()) {
            labels.extend(
                l.split(',')
                    .filter(|x| !x.is_empty())
                    .map(|x| x.to_ascii_lowercase()),
            );
        }
        let g = super::seats::group(&unit);
        let e = out.entry(g).or_insert_with(|| Served {
            owner: owner.clone(),
            repo: repo.clone(),
            labels: BTreeSet::new(),
        });
        e.labels.extend(labels);
    }
    out
}

/// The repositories of organizations' runner groups, asked of GitHub at most every
/// GROUP_SECS (organization -> (when, repositories, what is wrong with the group)).
#[derive(Debug, Default, Clone)]
pub struct GroupCache(pub BTreeMap<String, (i64, Vec<String>, Option<String>)>);

pub const GROUP_SECS: i64 = 300;

/// The private repositories runyard's runner group of an organization selects, and what is
/// wrong with the group if it lets others use the runners.
pub fn group_repos(api: &dyn Api, org: &str) -> Result<(Vec<String>, Option<String>), ApiError> {
    let g = crate::orggroup::GROUP;
    let v = api.get(
        org,
        &format!("/orgs/{org}/actions/runner-groups?per_page=100"),
    )?;
    let group = v
        .get("runner_groups")
        .and_then(|x| x.as_array())
        .and_then(|a| {
            a.iter()
                .find(|x| x.get("name").and_then(|n| n.as_str()) == Some(g))
        })
        .ok_or_else(|| ApiError::BadReply(format!("{org} has no runner group {g}")))?;
    let id = group
        .get("id")
        .and_then(|x| x.as_u64())
        .ok_or_else(|| ApiError::BadReply("a runner group without an id".into()))?;
    let mut problems = vec![];
    if group.get("visibility").and_then(|x| x.as_str()) != Some("selected") {
        problems.push("it is open to all repositories, not only selected ones".to_string());
    }
    if group
        .get("allows_public_repositories")
        .and_then(|x| x.as_bool())
        != Some(false)
    {
        problems.push("it allows public repositories".to_string());
    }
    let v = api.get(
        org,
        &format!("/orgs/{org}/actions/runner-groups/{id}/repositories?per_page=100"),
    )?;
    let mut repos = vec![];
    for r in v
        .get("repositories")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        let Some(name) = r.get("name").and_then(|x| x.as_str()) else {
            continue;
        };
        if r.get("private").and_then(|x| x.as_bool()) == Some(false) {
            problems.push(format!("it selects the public repository {org}/{name}"));
            continue;
        }
        repos.push(name.to_string());
    }
    repos.sort();
    let problem = (!problems.is_empty()).then(|| {
        format!(
            "runner group {g} of {org}: {}. Run `runyard sync` on your machine to close it; until then the job hooks refuse public repositories",
            problems.join("; ")
        )
    });
    Ok((repos, problem))
}

/// How many repositories are asked about at once. Each request takes at most 10 s; asked one by
/// one, a slow repository held up every other one. The number of requests does not change
/// (interval keeps a token within its rate limit).
pub const ASK_AT_ONCE: usize = 4;

/// What waits for each of `tasks`, asked [`ASK_AT_ONCE`] at a time; the answers in their order.
fn ask_all(api: &(dyn Api + Sync), tasks: &[Served], now: i64) -> Vec<Result<Need, ApiError>> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let answers: Vec<Mutex<Option<Result<Need, ApiError>>>> =
        tasks.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..ASK_AT_ONCE.min(tasks.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(s) = tasks.get(i) else { break };
                    let got = need_of(api, s, now);
                    if let Some(slot) = answers.get(i)
                        && let Ok(mut a) = slot.lock()
                    {
                        *a = Some(got);
                    }
                }
            });
        }
    });
    answers
        .into_iter()
        .map(|m| {
            m.into_inner().ok().flatten().unwrap_or_else(|| {
                Err(ApiError::Unreachable(
                    "the request was not made (its thread ended)".into(),
                ))
            })
        })
        .collect()
}

/// One look: the need of every served repository, or the reason it is unknown. A group GitHub
/// does not answer for this time keeps its answer of `prev` while that is fresh (State::group_at),
/// so that one slow or failing repository does not take the demand of all the others away.
pub fn look(
    api: &(dyn Api + Sync),
    served: &BTreeMap<String, Served>,
    cache: &mut GroupCache,
    now: i64,
    prev: Option<&State>,
) -> State {
    let mut st = State {
        at: now,
        repos: served
            .iter()
            .map(|(g, s)| {
                let name = if s.repo.is_empty() {
                    format!("{} (organization)", s.owner)
                } else {
                    format!("{}/{}", s.owner, s.repo)
                };
                (g.clone(), name)
            })
            .collect(),
        ..State::default()
    };
    // what each group is: its repositories to ask about, or why they are not known
    let mut asks: Vec<(String, Served)> = vec![];
    let mut unknown: BTreeMap<String, ApiError> = BTreeMap::new();
    for (g, s) in served {
        if !s.repo.is_empty() {
            asks.push((g.clone(), s.clone()));
            continue;
        }
        // an organization: the sum over the repositories of its runner group
        let fresh = cache
            .0
            .get(&s.owner)
            .filter(|(at, _, _)| now - *at < GROUP_SECS && now >= *at)
            .cloned();
        let (repos, problem) = match fresh {
            Some((_, r, p)) => (r, p),
            None => match group_repos(api, &s.owner) {
                Ok((r, p)) => {
                    cache.0.insert(s.owner.clone(), (now, r.clone(), p.clone()));
                    (r, p)
                }
                Err(e) => {
                    unknown.insert(g.clone(), e);
                    continue;
                }
            },
        };
        if let Some(p) = problem {
            st.org_problems.insert(s.owner.clone(), p);
        }
        if repos.is_empty() {
            st.groups.insert(g.clone(), Need::default());
        }
        for repo in repos {
            asks.push((
                g.clone(),
                Served {
                    owner: s.owner.clone(),
                    repo,
                    labels: s.labels.clone(),
                },
            ));
        }
    }
    let tasks: Vec<Served> = asks.iter().map(|x| x.1.clone()).collect();
    for ((g, _), got) in asks.iter().zip(ask_all(api, &tasks, now)) {
        if unknown.contains_key(g) {
            continue;
        }
        match got {
            Ok(n) => {
                let total = st.groups.entry(g.clone()).or_default();
                total.queued += n.queued;
                total.oldest = total.oldest.max(n.oldest);
                total.other_labels += n.other_labels;
                total.names.extend(n.names);
                total.jobs.extend(n.jobs);
            }
            Err(e) => {
                // an organization is known only with every repository of its group
                st.groups.remove(g);
                unknown.insert(g.clone(), e);
            }
        }
    }
    let mut failed: Vec<String> = vec![];
    for (g, e) in unknown {
        // only a passing failure (GitHub not reached, or its own error) keeps the last answer: a
        // token GitHub rejects, or none, means seats by turns at once, as before
        let passing = match &e {
            ApiError::Unreachable(_) => true,
            ApiError::Http { status, .. } => *status >= 500,
            _ => false,
        };
        let e = e.to_string();
        let kept = prev.filter(|_| passing).and_then(|p| {
            let at = p.group_at.get(&g).copied().unwrap_or(p.at);
            (p.fallback.is_none() && now >= at && now - at <= FRESH_SECS)
                .then(|| p.groups.get(&g).cloned().map(|n| (n, at)))
                .flatten()
        });
        match kept {
            Some((n, at)) => {
                st.groups.insert(g.clone(), n);
                st.group_at.insert(g.clone(), at);
                st.late.insert(g, e);
            }
            None if !failed.contains(&e) => failed.push(e),
            None => {}
        }
    }
    if !failed.is_empty() {
        st.fallback = Some(failed.join("; "));
    } else if served.is_empty() {
        st.fallback = Some("no runner records found".into());
    }
    st
}

/// owner/repo (lowercase) of every repository the runners here serve, organizations' included
/// as far as the cache knows them.
pub fn served_repos(served: &BTreeMap<String, Served>, cache: &GroupCache) -> BTreeSet<String> {
    let mut have = BTreeSet::new();
    for s in served.values() {
        if s.repo.is_empty() {
            for r in cache.0.get(&s.owner).map(|c| &c.1).into_iter().flatten() {
                have.insert(format!("{}/{r}", s.owner).to_ascii_lowercase());
            }
        } else {
            have.insert(format!("{}/{}", s.owner, s.repo).to_ascii_lowercase());
        }
    }
    have
}

/// How many repositories a look asks about (for the interval between looks).
pub fn repos_asked(served: &BTreeMap<String, Served>, cache: &GroupCache) -> usize {
    served
        .values()
        .map(|s| {
            if s.repo.is_empty() {
                cache.0.get(&s.owner).map_or(1, |c| c.1.len().max(1))
            } else {
                1
            }
        })
        .sum()
}

/// Seconds between looks: `poll`, longer when many repositories are asked about, so that one
/// token stays near 3,000 requests an hour (about two requests per repository and look). Never
/// past FRESH_SECS, or the look would be stale before the next.
pub fn interval(poll: f64, repos: usize) -> f64 {
    poll.max((repos as f64 * 2.4).min((FRESH_SECS - 10) as f64))
}

/// Where runyard-scout writes the time (Unix seconds) it started: a look older than that is
/// from before it, and is not a sign of a stuck runyard-scout while its first look runs.
pub fn started_path() -> PathBuf {
    crate::host::scout::dir().join("scout.started")
}

pub fn mark_started(path: &Path, epoch: i64) {
    let _ = fs::write(path, format!("{epoch}\n"));
}

pub fn load_started(path: &Path) -> Option<i64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// How seats are given, in one line, and whether that needs a look (a token GitHub refuses, or
/// no look for a while). A missing token is not a problem: turns are the default. `started`:
/// when runyard-scout started (started_path); right after a start, its first look at GitHub
/// may still run (the network check comes first), and an older look is no problem then.
pub fn summary(st: Option<&State>, now: i64, started: Option<i64>) -> (String, bool) {
    let Some(st) = st else {
        return (
            "by turns: an idle runner gives its seat up after 30 s (runyard-scout has not asked GitHub for queued jobs yet)".into(),
            false,
        );
    };
    if let Some(f) = &st.fallback {
        let problem = !f.split("; ").all(|x| x.starts_with("no read token"));
        return (
            format!(
                "by turns: an idle runner gives its seat up after 30 s; queued jobs unknown: {f}"
            ),
            problem,
        );
    }
    let age = now - st.at;
    if st.fresh(now).is_none() {
        if let Some(s) = started.filter(|s| st.at < *s && now >= *s && now - s <= FRESH_SECS) {
            return (
                format!(
                    "by turns until runyard-scout's first look at queued jobs (it started {} s ago; the last look, {age} s old, is from before)",
                    now - s
                ),
                false,
            );
        }
        return (
            format!(
                "by turns: the last look at queued jobs is {age} s old (is runyard-scout.service running?)"
            ),
            true,
        );
    }
    let mut waiting: Vec<String> = st
        .groups
        .iter()
        .filter(|(_, n)| n.queued > 0 || n.other_labels > 0)
        .map(|(g, n)| {
            let repo = st.repos.get(g).cloned().unwrap_or_else(|| g.clone());
            let mut s = format!("{repo} {} queued", n.queued);
            if n.queued > 0 {
                s.push_str(&format!(" (oldest {} s)", n.oldest));
            }
            if n.other_labels > 0 {
                s.push_str(&format!(
                    ", {} asking for labels these runners lack",
                    n.other_labels
                ));
            }
            s
        })
        .collect();
    if waiting.is_empty() {
        waiting.push("no job queued".into());
    }
    // the repositories GitHub did not answer for this time: their last answer stands in
    let late: Vec<String> = st
        .late
        .iter()
        .map(|(g, e)| {
            let repo = st.repos.get(g).cloned().unwrap_or_else(|| g.clone());
            let at = st.group_at.get(g).copied().unwrap_or(st.at);
            format!("{repo} as of {} s ago ({e})", now - at)
        })
        .collect();
    let late = if late.is_empty() {
        String::new()
    } else {
        format!(
            "; not answered this time, so the last answer is used: {}",
            late.join("; ")
        )
    };
    (
        format!(
            "to the repositories whose jobs are queued (GitHub asked {age} s ago): {}{late}",
            waiting.join("; ")
        ),
        false,
    )
}

// ---- repositories with queued jobs and no runner here (D3) -----------------------------------
// The host never registers runners by itself: that needs administration rights on the
// repository, which stay on the administrator's machine (`runyard sync` there). With the read
// tokens it already has, it only notices private repositories of those owners whose jobs wait for
// runners like these, and status and doctor say so.

/// How often the owners' repositories are looked through (seconds). They are many requests, and
/// a new repository is rare.
pub const UNSERVED_SECS: i64 = 300;
/// At most this many pages of 100 repositories per owner.
const REPO_PAGES: u32 = 10;

/// The owners with a token file here (valid owner names only), sorted.
pub fn token_owners(dir: &Path) -> Vec<String> {
    let prefix = if is_credentials(dir) {
        format!("{CREDENTIAL}_")
    } else {
        String::new()
    };
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .strip_prefix(prefix.as_str())
                        .map(String::from)
                })
                .filter(|o| valid_owner(o))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// The private, unarchived repositories of `owner` that its token can read.
pub fn private_repos(api: &dyn Api, owner: &str) -> Result<Vec<String>, ApiError> {
    let mut out: Vec<String> = vec![];
    for page in 1..=REPO_PAGES {
        let v = api.get(
            owner,
            &format!(
                "/user/repos?visibility=private&affiliation=owner,organization_member&per_page=100&page={page}"
            ),
        )?;
        let list = v
            .as_array()
            .ok_or_else(|| ApiError::BadReply("no repository list".into()))?;
        for r in list {
            let mine = r
                .pointer("/owner/login")
                .and_then(|x| x.as_str())
                .is_some_and(|l| l.eq_ignore_ascii_case(owner));
            let private = r.get("private").and_then(|x| x.as_bool()) == Some(true);
            let archived = r.get("archived").and_then(|x| x.as_bool()) == Some(true);
            if let Some(name) = r.get("name").and_then(|x| x.as_str())
                && mine
                && private
                && !archived
            {
                out.push(name.to_string());
            }
        }
        if list.len() < 100 {
            break;
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Queued jobs that runners with `labels` could take, in the private repositories of the token
/// owners that have no runner here. Err is why a look failed (the others are still kept).
pub fn look_unserved(
    api: &dyn Api,
    owners: &[String],
    have: &BTreeSet<String>,
    labels: &BTreeSet<String>,
    now: i64,
) -> (BTreeMap<String, Need>, Option<String>) {
    let mut out = BTreeMap::new();
    let mut failed: Vec<String> = vec![];
    for owner in owners {
        let repos = match private_repos(api, owner) {
            Ok(r) => r,
            Err(e) => {
                let e = e.to_string();
                if !failed.contains(&e) {
                    failed.push(e);
                }
                continue;
            }
        };
        for repo in repos {
            let full = format!("{owner}/{repo}");
            if have.contains(&full.to_ascii_lowercase()) {
                continue;
            }
            let s = Served {
                owner: owner.clone(),
                repo,
                labels: labels.clone(),
            };
            match need_of(api, &s, now) {
                Ok(n) if n.queued > 0 => {
                    out.insert(full, n);
                }
                Ok(_) => {}
                Err(e) => {
                    let e = e.to_string();
                    if !failed.contains(&e) {
                        failed.push(e);
                    }
                }
            }
        }
    }
    (out, (!failed.is_empty()).then(|| failed.join("; ")))
}

/// What is wrong with organizations' runner groups, if anything (from a fresh look).
/// How often the served repositories' visibility is asked (one request per repository).
pub const PUBLIC_SECS: i64 = 300;

/// PUBLIC_SECS, or RUNYARD_PUBLIC_POLL in tests.
pub fn public_secs() -> i64 {
    crate::host::test_env("RUNYARD_PUBLIC_POLL")
        .and_then(|v| v.parse().ok())
        .unwrap_or(PUBLIC_SECS)
}

/// Is the repository public? GitHub's answer for owner/repo, with the owner's read token.
pub fn is_public(api: &dyn Api, owner: &str, repo: &str) -> Result<bool, ApiError> {
    let v = api.get(owner, &format!("/repos/{owner}/{repo}"))?;
    let private = v.get("private").and_then(|x| x.as_bool());
    let visibility = v.get("visibility").and_then(|x| x.as_str());
    match (private, visibility) {
        (Some(false), _) | (_, Some("public")) => Ok(true),
        (Some(true), _) => Ok(false),
        _ => Err(ApiError::BadReply(format!(
            "{owner}/{repo}: no private or visibility in GitHub's answer"
        ))),
    }
}

/// The served repositories that are public now (group -> owner/repo). A repository GitHub does
/// not answer for keeps what `before` says of it.
pub fn look_public(
    api: &dyn Api,
    served: &BTreeMap<String, Served>,
    before: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (g, s) in served.iter().filter(|(_, s)| !s.repo.is_empty()) {
        let full = format!("{}/{}", s.owner, s.repo);
        let public = match is_public(api, &s.owner, &s.repo) {
            Ok(p) => p,
            Err(_) => before.contains_key(g),
        };
        if public {
            out.insert(g.clone(), full);
        }
    }
    out
}

/// The line for status and doctor about public repositories with runners here, if any.
pub fn public_summary(st: Option<&State>) -> Option<String> {
    let st = st?;
    if st.public.is_empty() {
        return None;
    }
    let mut names: Vec<&str> = st.public.values().map(String::as_str).collect();
    names.dedup();
    let verb = if names.len() == 1 { "is" } else { "are" };
    Some(format!(
        "{} {verb} public: their runners get no seat, an idle one is stopped and its files are emptied, and the job hook refuses their jobs. Run `runyard sync` on your machine to remove them",
        names.join(", ")
    ))
}

pub fn org_summary(st: Option<&State>, now: i64) -> Option<String> {
    let st = st?;
    if st.org_problems.is_empty() || now - st.at > FRESH_SECS * 4 {
        return None;
    }
    Some(
        st.org_problems
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// The line for status and doctor about repositories whose jobs wait for runners this host does
/// not have, if any.
pub fn unserved_summary(st: Option<&State>, now: i64) -> Option<String> {
    let st = st?;
    if let Some(e) = &st.unserved_error
        && now - st.unserved_at <= 3 * UNSERVED_SECS
    {
        return Some(format!(
            "could not look for private repositories whose jobs wait for runners like these: {e}"
        ));
    }
    if st.unserved.is_empty() || now - st.unserved_at > 3 * UNSERVED_SECS {
        return None;
    }
    let list: Vec<String> = st
        .unserved
        .iter()
        .map(|(r, n)| format!("{r} {} queued (oldest {} s)", n.queued, n.oldest))
        .collect();
    Some(format!(
        "jobs wait for runners like these in repositories with no runner on this host: {}. Run `runyard sync` on your machine: it finds them and adds runners",
        list.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    /// The paths asked, from any thread (look asks several at once).
    struct Asked(Mutex<Vec<String>>);
    impl Asked {
        fn new(v: Vec<String>) -> Self {
            Asked(Mutex::new(v))
        }
        fn borrow(&self) -> MutexGuard<'_, Vec<String>> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }
        fn borrow_mut(&self) -> MutexGuard<'_, Vec<String>> {
            self.borrow()
        }
    }

    struct Fake {
        answers: BTreeMap<String, Result<serde_json::Value, ApiError>>,
        asked: Asked,
    }
    impl Api for Fake {
        fn get(&self, _owner: &str, path: &str) -> Result<serde_json::Value, ApiError> {
            self.asked.borrow_mut().push(path.to_string());
            self.answers
                .get(path)
                .cloned()
                .unwrap_or(Ok(serde_json::json!({"workflow_runs": [], "jobs": []})))
        }
    }

    fn served() -> Served {
        Served {
            owner: "acme".into(),
            repo: "paper".into(),
            labels: ["self-hosted", "linux", "x64", "lab"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }

    #[test]
    fn times() {
        assert_eq!(epoch_of("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_of("2026-12-11T16:47:24Z"), Some(1797007644));
        assert_eq!(epoch_of("2000-03-01T00:00:00Z"), Some(951868800));
        assert_eq!(epoch_of("nonsense"), None);
    }

    #[test]
    fn labels() {
        let s = served();
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(takes(
            &s.labels,
            &v(&["self-hosted", "Linux", "X64", "lab"])
        ));
        assert!(takes(&s.labels, &v(&["self-hosted"])));
        assert!(!takes(&s.labels, &v(&["ubuntu-latest"])));
        assert!(!takes(&s.labels, &v(&["self-hosted", "gpu"])));
    }

    #[test]
    fn counts_queued_jobs_of_queued_and_running_runs() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "/repos/acme/paper/actions/runs?status=queued&per_page=10".to_string(),
            Ok(serde_json::json!({"workflow_runs": [{"id": 7}]})),
        );
        answers.insert(
            "/repos/acme/paper/actions/runs?status=in_progress&per_page=10".to_string(),
            Ok(serde_json::json!({"workflow_runs": [{"id": 5}]})),
        );
        answers.insert(
            "/repos/acme/paper/actions/runs/7/jobs?filter=latest&per_page=100".to_string(),
            Ok(serde_json::json!({"jobs": [
                {"status": "queued", "name": "build", "html_url": "https://github.com/acme/paper/actions/runs/7/job/70", "labels": ["self-hosted", "Linux", "X64", "lab"], "created_at": "2026-12-11T10:00:00Z"},
                {"status": "queued", "labels": ["self-hosted", "gpu"], "created_at": "2026-12-11T10:00:00Z"},
                {"status": "queued", "labels": ["ubuntu-latest"], "created_at": "2026-12-11T10:00:00Z"}
            ]})),
        );
        answers.insert(
            "/repos/acme/paper/actions/runs/5/jobs?filter=latest&per_page=100".to_string(),
            Ok(serde_json::json!({"jobs": [
                {"status": "in_progress", "labels": ["self-hosted", "lab"]},
                {"status": "queued", "name": "test (1)", "labels": ["self-hosted", "lab"], "created_at": "2026-12-11T09:59:00Z"}
            ]})),
        );
        let api = Fake {
            answers,
            asked: Asked::new(vec![]),
        };
        let now = epoch_of("2026-12-11T10:01:00Z").unwrap_or(0);
        let n = need_of(&api, &served(), now);
        assert_eq!(
            n,
            Ok(Need {
                queued: 2,
                oldest: 120,
                other_labels: 1,
                names: vec!["build".into(), "test (1)".into()],
                jobs: vec![runyard_scheduler::seats::Queued {
                    url: "https://github.com/acme/paper/actions/runs/7/job/70".into(),
                    waited: 60,
                }],
            })
        );
    }

    #[test]
    fn an_error_means_turns() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "/repos/acme/paper/actions/runs?status=queued&per_page=10".to_string(),
            Err(ApiError::NoToken {
                owner: "acme".into(),
            }),
        );
        let api = Fake {
            answers,
            asked: Asked::new(vec![]),
        };
        let mut m = BTreeMap::new();
        m.insert("runyard-runner@acme.paper".to_string(), served());
        let st = look(&api, &m, &mut GroupCache::default(), 100, None);
        assert!(
            st.fallback
                .as_deref()
                .is_some_and(|f| f.contains("no read token for acme"))
        );
        assert_eq!(st.fresh(100), None);
        let ok = look(
            &Fake {
                answers: BTreeMap::new(),
                asked: Asked::new(vec![]),
            },
            &m,
            &mut GroupCache::default(),
            100,
            None,
        );
        assert!(ok.fresh(150).is_some());
        assert!(ok.fresh(100 + FRESH_SECS + 1).is_none());
    }

    #[test]
    fn http_answers() {
        assert_eq!(
            classify("o", "/x", 401, ""),
            Err(ApiError::Rejected { owner: "o".into() })
        );
        assert_eq!(
            classify("o", "/x", 403, "API rate limit exceeded"),
            Err(ApiError::RateLimited)
        );
        assert!(matches!(
            classify("o", "/x", 404, "Not Found"),
            Err(ApiError::NoAccess { .. })
        ));
        assert!(classify("o", "/x", 200, "{}").is_ok());
    }

    #[test]
    fn owners_and_tokens() {
        assert!(valid_owner("acme-lab"));
        assert!(!valid_owner("../etc"));
        assert!(!valid_owner("-x"));
        assert!(looks_like_pat(&format!("github_pat_{}", "A".repeat(70))));
        assert!(!looks_like_pat("short"));
        assert!(!looks_like_pat(&format!("ghp_{} x", "A".repeat(40))));
        assert!(safe_path(
            "/repos/a/b/actions/runs?status=queued&per_page=10"
        ));
        assert!(!safe_path("/repos/a\"\nurl=evil"));
    }
    #[test]
    fn an_old_look_from_before_the_masters_start_is_no_problem_for_a_while() {
        let st = State {
            at: 100,
            ..State::default()
        };
        // stale, and runyard-scout has not started since: something is wrong
        let (line, problem) = summary(Some(&st), 100 + FRESH_SECS + 1000, None);
        assert!(problem, "{line}");
        assert!(line.contains("is runyard-scout.service running?"), "{line}");
        let (_, problem) = summary(Some(&st), 1200, Some(50));
        assert!(problem);
        // it started 10 s ago, after that look: its first look may still run
        let (line, problem) = summary(Some(&st), 1200, Some(1190));
        assert!(!problem, "{line}");
        assert!(line.contains("it started 10 s ago"), "{line}");
        // and long after its start, still no look: a problem again
        let (_, problem) = summary(Some(&st), 1200 + FRESH_SECS + 1, Some(1190));
        assert!(problem);
        // a load of what mark_started wrote
        let d = std::env::temp_dir().join(format!("runyard-started-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        let f = d.join("scout.started");
        mark_started(&f, 1190);
        assert_eq!(load_started(&f), Some(1190));
        assert_eq!(load_started(&d.join("none")), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn finds_queued_jobs_of_repositories_without_runners() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "/user/repos?visibility=private&affiliation=owner,organization_member&per_page=100&page=1".to_string(),
            Ok(serde_json::json!([
                {"name": "paper", "owner": {"login": "acme"}, "private": true, "archived": false},
                {"name": "fresh", "owner": {"login": "acme"}, "private": true, "archived": false},
                {"name": "quiet", "owner": {"login": "acme"}, "private": true, "archived": false},
                {"name": "old", "owner": {"login": "acme"}, "private": true, "archived": true},
                {"name": "open", "owner": {"login": "acme"}, "private": false, "archived": false},
                {"name": "theirs", "owner": {"login": "other"}, "private": true, "archived": false}
            ])),
        );
        answers.insert(
            format!("/repos/acme/fresh/actions/runs?status=queued&per_page={RUNS_PER_REPO}"),
            Ok(serde_json::json!({"workflow_runs": [{"id": 7}]})),
        );
        answers.insert(
            "/repos/acme/fresh/actions/runs/7/jobs?filter=latest&per_page=100".to_string(),
            Ok(serde_json::json!({"jobs": [
                {"status": "queued", "labels": ["self-hosted", "lab"], "created_at": "1970-01-01T00:00:00Z"},
                {"status": "queued", "labels": ["ubuntu-latest"]}
            ]})),
        );
        let api = Fake {
            answers,
            asked: Asked::new(vec![]),
        };
        let mut served_map = BTreeMap::new();
        served_map.insert("acme.paper".to_string(), served());
        let (u, err) = look_unserved(
            &api,
            &["acme".to_string()],
            &served_repos(&served_map, &GroupCache::default()),
            &served().labels,
            60,
        );
        assert_eq!(err, None);
        assert_eq!(u.keys().collect::<Vec<_>>(), vec!["acme/fresh"]);
        assert_eq!(u["acme/fresh"].queued, 1);
        let asked = api.asked.borrow();
        for gone in ["paper", "old", "open", "theirs"] {
            assert!(
                !asked
                    .iter()
                    .any(|a| a.contains(&format!("/repos/acme/{gone}/"))),
                "{gone}"
            );
        }
        let st = State {
            at: 60,
            unserved: u,
            unserved_at: 60,
            ..State::default()
        };
        let line = unserved_summary(Some(&st), 70).unwrap_or_default();
        assert!(line.contains("acme/fresh 1 queued (oldest 60 s)"), "{line}");
        assert!(line.contains("runyard sync"), "{line}");
        assert_eq!(unserved_summary(Some(&st), 60 + 4 * UNSERVED_SECS), None);
        let failed = State {
            unserved_error: Some("GitHub rejected the read token for acme".into()),
            unserved_at: 60,
            ..State::default()
        };
        assert!(
            unserved_summary(Some(&failed), 70)
                .unwrap_or_default()
                .contains("could not look")
        );
        assert!(safe_path(
            "/user/repos?visibility=private&affiliation=owner,organization_member&per_page=100&page=1"
        ));
    }

    #[test]
    fn token_owners_skips_odd_names() {
        let d = std::env::temp_dir().join(format!("runyard-owners-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        for n in ["acme", "beta-lab", ".hidden", "bad--name"] {
            let _ = fs::write(d.join(n), "x");
        }
        assert_eq!(token_owners(&d), vec!["acme", "beta-lab"]);
        let _ = fs::remove_dir_all(&d);
    }
    #[test]
    fn an_organization_counts_the_jobs_of_its_group() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "/orgs/lab/actions/runner-groups?per_page=100".to_string(),
            Ok(serde_json::json!({"runner_groups": [
                {"id": 1, "name": "Default", "visibility": "all"},
                {"id": 7, "name": "runyard", "visibility": "selected", "allows_public_repositories": false}
            ]})),
        );
        answers.insert(
            "/orgs/lab/actions/runner-groups/7/repositories?per_page=100".to_string(),
            Ok(serde_json::json!({"repositories": [
                {"name": "a", "private": true}, {"name": "b", "private": true}
            ]})),
        );
        for r in ["a", "b"] {
            answers.insert(
                format!("/repos/lab/{r}/actions/runs?status=queued&per_page={RUNS_PER_REPO}"),
                Ok(serde_json::json!({"workflow_runs": [{"id": 1}]})),
            );
            answers.insert(
                format!("/repos/lab/{r}/actions/runs/1/jobs?filter=latest&per_page=100"),
                Ok(serde_json::json!({"jobs": [
                    {"status": "queued", "labels": ["self-hosted", "lab"], "created_at": "1970-01-01T00:00:00Z"}
                ]})),
            );
        }
        let api = Fake {
            answers,
            asked: Asked::new(vec![]),
        };
        let mut m = BTreeMap::new();
        m.insert(
            "runyard-runner@lab".to_string(),
            Served {
                owner: "lab".into(),
                repo: String::new(),
                labels: served().labels,
            },
        );
        let mut cache = GroupCache::default();
        let st = look(&api, &m, &mut cache, 100, None);
        assert_eq!(st.fallback, None);
        assert_eq!(st.groups["runyard-runner@lab"].queued, 2);
        assert_eq!(st.repos["runyard-runner@lab"], "lab (organization)");
        assert!(st.org_problems.is_empty());
        let have = served_repos(&m, &cache);
        assert!(have.contains("lab/a") && have.contains("lab/b"));
        assert_eq!(repos_asked(&m, &cache), 2);
        // the group is asked again only after GROUP_SECS
        let before = api.asked.borrow().len();
        let _ = look(&api, &m, &mut cache, 110, None);
        let groups_asked = api.asked.borrow()[before..]
            .iter()
            .filter(|p| p.contains("runner-groups"))
            .count();
        assert_eq!(groups_asked, 0);
        assert_eq!(interval(15.0, 3), 15.0);
        assert_eq!(interval(15.0, 20), 48.0);
        assert_eq!(interval(15.0, 500), (FRESH_SECS - 10) as f64);
    }

    #[test]
    fn a_repository_made_public_is_found_and_an_unanswered_one_keeps_what_was_known() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "/repos/acme/open".to_string(),
            Ok(serde_json::json!({"private": false, "visibility": "public"})),
        );
        answers.insert(
            "/repos/acme/paper".to_string(),
            Ok(serde_json::json!({"private": true, "visibility": "private"})),
        );
        answers.insert(
            "/repos/acme/odd".to_string(),
            Ok(serde_json::json!({"name": "odd"})),
        );
        answers.insert("/repos/acme/gone".to_string(), Err(ApiError::RateLimited));
        let api = Fake {
            answers,
            asked: Asked::new(vec![]),
        };
        let one = |repo: &str| Served {
            owner: "acme".into(),
            repo: repo.into(),
            labels: BTreeSet::new(),
        };
        let served: BTreeMap<String, Served> = ["open", "paper", "odd", "gone"]
            .iter()
            .map(|r| (format!("g-{r}"), one(r)))
            .chain(std::iter::once((
                "g-org".to_string(),
                Served {
                    owner: "lab".into(),
                    repo: String::new(),
                    labels: BTreeSet::new(),
                },
            )))
            .collect();
        let before: BTreeMap<String, String> =
            [("g-gone".to_string(), "acme/gone".to_string())].into();
        let public = look_public(&api, &served, &before);
        assert_eq!(
            public.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["g-gone", "g-open"]
        );
        // a private repository GitHub could not answer for is not taken for public
        assert!(!look_public(&api, &served, &BTreeMap::new()).contains_key("g-gone"));
        // an organization's repositories are checked through its runner group, not here
        assert!(!api.asked.borrow().iter().any(|a| a.contains("/repos/lab")));
        let st = State {
            public,
            ..State::default()
        };
        let line = public_summary(Some(&st)).unwrap_or_default();
        assert!(
            line.starts_with("acme/gone, acme/open are public"),
            "{line}"
        );
        assert_eq!(public_summary(Some(&State::default())), None);
    }

    #[test]
    fn an_open_group_is_a_problem() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "/orgs/lab/actions/runner-groups?per_page=100".to_string(),
            Ok(serde_json::json!({"runner_groups": [
                {"id": 7, "name": "runyard", "visibility": "all", "allows_public_repositories": true}
            ]})),
        );
        answers.insert(
            "/orgs/lab/actions/runner-groups/7/repositories?per_page=100".to_string(),
            Ok(serde_json::json!({"repositories": [{"name": "open", "private": false}]})),
        );
        let api = Fake {
            answers,
            asked: Asked::new(vec![]),
        };
        let (repos, problem) = group_repos(&api, "lab").unwrap_or_default();
        assert!(repos.is_empty());
        let p = problem.unwrap_or_default();
        assert!(p.contains("open to all repositories"), "{p}");
        assert!(p.contains("allows public repositories"), "{p}");
        assert!(p.contains("public repository lab/open"), "{p}");
        let st = State {
            at: 100,
            org_problems: [("lab".to_string(), p)].into_iter().collect(),
            ..State::default()
        };
        assert!(org_summary(Some(&st), 110).is_some());
        let none = group_repos(
            &Fake {
                answers: BTreeMap::new(),
                asked: Asked::new(vec![]),
            },
            "lab",
        );
        assert!(none.is_err());
    }

    #[test]
    fn token_expiry_from_githubs_header() {
        assert_eq!(parse_expiry("1970-01-02 00:00:00 UTC"), Some(86400));
        assert_eq!(
            parse_expiry("2026-12-31 09:00:00 +0900"),
            parse_expiry("2026-12-31 00:00:00 UTC")
        );
        assert_eq!(
            parse_expiry("2026-12-31 00:00:00 UTC"),
            Some(days_from_civil(2026, 12, 31) * 86400)
        );
        let (y, m, d) = crate::host::civil_from_days(days_from_civil(2028, 2, 29));
        assert_eq!((y, m, d), (2028, 2, 29));
        assert_eq!(parse_expiry(""), None);
        assert_eq!(parse_expiry("next week"), None);
        assert_eq!(parse_expiry("2026-13-01 00:00:00 UTC"), None);
        let dir = std::env::temp_dir().join(format!("runyard-expiry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        note_expiry(&dir, "acme", "1970-01-11 00:00:00 UTC");
        note_expiry(&dir, "../x", "1970-01-11 00:00:00 UTC");
        assert_eq!(expiries(&dir), vec![("acme".to_string(), 10 * 86400)]);
        assert_eq!(expiry_summary(&dir, 0), Some(("read token: acme's expires in 10 day(s); create a new one and run `runyard token set OWNER --host <host>` (until then seats go by turns)".into(), false)));
        assert!(
            expiry_summary(&dir, 11 * 86400)
                .is_some_and(|(t, gone)| gone && t.contains("acme's expired"))
        );
        assert_eq!(expiry_summary(&dir, -30 * 86400), None);
        // a new token without an expiry: the note goes
        note_expiry(&dir, "acme", "");
        assert_eq!(expiries(&dir), vec![]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stand-in GitHub that takes a while to answer and counts the requests in flight.
    struct Slow {
        now: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
        failing: &'static str,
    }
    impl Api for Slow {
        fn get(&self, _owner: &str, path: &str) -> Result<serde_json::Value, ApiError> {
            use std::sync::atomic::Ordering;
            let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(n, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(30));
            self.now.fetch_sub(1, Ordering::SeqCst);
            if !self.failing.is_empty() && path.contains(self.failing) {
                return Err(ApiError::Unreachable("timed out".into()));
            }
            Ok(serde_json::json!({"workflow_runs": [], "jobs": []}))
        }
    }

    fn many(n: usize) -> BTreeMap<String, Served> {
        (0..n)
            .map(|i| {
                (
                    format!("runyard-runner@acme.r{i}"),
                    Served {
                        repo: format!("r{i}"),
                        ..served()
                    },
                )
            })
            .collect()
    }

    #[test]
    fn repositories_are_asked_about_a_few_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let api = Slow {
            now: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            failing: "",
        };
        let st = look(&api, &many(12), &mut GroupCache::default(), 100, None);
        assert_eq!(st.fallback, None);
        assert_eq!(st.groups.len(), 12);
        let most = api.most.load(Ordering::SeqCst);
        assert!(most > 1 && most <= ASK_AT_ONCE, "{most} at once");
    }

    #[test]
    fn a_repository_github_does_not_answer_for_keeps_its_last_answer_while_fresh() {
        use std::sync::atomic::AtomicUsize;
        let m = many(3);
        let ok = Slow {
            now: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            failing: "",
        };
        let first = look(&ok, &m, &mut GroupCache::default(), 100, None);
        assert!(first.fresh(100).is_some());
        let one_down = Slow {
            now: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            failing: "/repos/acme/r1/",
        };
        // the others are answered now; r1 keeps its answer of 100, and says why
        let second = look(&one_down, &m, &mut GroupCache::default(), 150, Some(&first));
        assert_eq!(second.fallback, None);
        assert_eq!(second.groups.len(), 3);
        assert_eq!(second.group_at.get("runyard-runner@acme.r1"), Some(&100));
        assert!(second.late["runyard-runner@acme.r1"].contains("timed out"));
        let (said, _) = summary(Some(&second), 150, None);
        assert!(said.contains("acme/r1 as of 50 s ago"), "{said}");
        // the demand is as old as its oldest answer
        assert!(second.fresh(100 + FRESH_SECS).is_some());
        assert!(second.fresh(101 + FRESH_SECS).is_none());
        // once r1's last answer is too old, the demand is unknown: seats by turns
        let third = look(
            &one_down,
            &m,
            &mut GroupCache::default(),
            200,
            Some(&second),
        );
        assert!(
            third
                .fallback
                .as_deref()
                .is_some_and(|f| f.contains("timed out"))
        );
        assert!(third.fresh(200).is_none());
        // without an earlier answer, as before: unknown
        let alone = look(&one_down, &m, &mut GroupCache::default(), 150, None);
        assert!(alone.fresh(150).is_none());
        // a token GitHub rejects is no passing failure: seats by turns at once
        let mut answers = BTreeMap::new();
        answers.insert(
            "/repos/acme/r1/actions/runs?status=queued&per_page=10".to_string(),
            Err(ApiError::Rejected {
                owner: "acme".into(),
            }),
        );
        let rejected = Fake {
            answers,
            asked: Asked::new(vec![]),
        };
        let fourth = look(&rejected, &m, &mut GroupCache::default(), 150, Some(&first));
        assert!(fourth.fresh(150).is_none());
        assert!(
            fourth
                .fallback
                .as_deref()
                .is_some_and(|f| f.contains("rejected"))
        );
    }
}
