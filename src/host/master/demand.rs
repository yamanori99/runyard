//! Demand: which repositories have jobs queued for this host's runners, so that seats go where
//! work waits (runyard-master, master.rs, and the seat queue, seats.rs).
//!
//! Every POLL seconds (15) runyard-scout asks GitHub, for each repository with runners here, for
//! its queued and in-progress workflow runs and their queued jobs, and counts the jobs that this
//! host's runners of that repository could take (their labels are all among the runners'). The
//! answer goes to /run/runyard-scout/out/demand.json, which the seat queue and `status` read.
//!
//! GitHub allows a token's user a number of requests an hour (5,000), whichever token and host
//! they come from. So that several hosts and the user's own tools fit in it, runyard-scout asks
//! with the ETag of the answer it has, and an answer that did not change does not count ([`Memo`]);
//! it slows its looks as the limit runs low ([`paced`]) and leaves the last twentieth alone
//! ([`Rate::reserve`]). When the limit is used up all the same, seats go by turns, in longer
//! turns ([`LIMITED_DWELL`]), until GitHub counts again; an older answer is never used in its
//! place ([`FRESH_SECS`]). GitHub also refuses too many requests in a short time (its secondary
//! rate limit), whatever is left of the hour's: that is over within a minute or so, and is waited
//! out as GitHub asks ([`Memo::pause`]).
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
    /// The hour's requests are used up (or all but the reserve, [`Rate::reserve`]).
    RateLimited,
    /// GitHub's secondary rate limit: too many requests in a short time, whatever is left of the
    /// hour's. Nothing is asked until the pause is over ([`Memo::pause`]).
    Pause,
    Http {
        path: String,
        status: u16,
    },
    BadReply(String),
}

impl ApiError {
    /// An answer about one repository that the next request would get again: 403, 404, a redirect.
    fn lasting(&self) -> bool {
        match self {
            ApiError::NoAccess { .. } => true,
            ApiError::Http { status, .. } => (300..500).contains(status),
            _ => false,
        }
    }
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
                "GitHub answered {status} for {path}: the read token does not cover this repository (give it Actions: read and Metadata: read on it), or the repository is gone"
            ),
            ApiError::Http { path, status } if matches!(status, 301 | 302 | 307 | 308) => write!(
                f,
                "GitHub answered HTTP {status} for {path}: the repository was renamed or transferred"
            ),
            ApiError::RateLimited => write!(f, "{USED_UP}"),
            ApiError::Pause => write!(
                f,
                "GitHub asked for a pause (its secondary rate limit: too many requests in a short time)"
            ),
            ApiError::Http { path, status } => {
                write!(f, "GitHub answered HTTP {status} for {path}")
            }
            ApiError::BadReply(e) => write!(f, "GitHub's answer could not be read ({e})"),
        }
    }
}

/// The error of [`ApiError::RateLimited`]; [`State::rate_limited`] knows the fallback by it.
const USED_UP: &str = "GitHub's rate limit for the read token is used up";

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

/// GitHub's count of the requests a token's user may still make (the response headers
/// `x-ratelimit-limit`, `-remaining` and `-reset`). The count belongs to the user, not to the
/// token: every host that asks with a token of the same user, and that user's own tools, draw on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rate {
    pub limit: u64,
    pub remaining: u64,
    /// Unix time at which GitHub starts the count again.
    pub reset: i64,
}

impl Rate {
    /// What is left for others: the last twentieth of the limit is not asked for.
    pub fn reserve(&self) -> u64 {
        self.limit / 20
    }

    /// Nothing may be asked now: only the reserve is left, and the count has not started again.
    pub fn spent(&self, now: i64) -> bool {
        self.remaining <= self.reserve() && now < self.reset
    }
}

/// "5000 4321 1797781864" (limit, remaining, reset), as curl writes the three headers.
pub fn parse_rate(h: &str) -> Option<Rate> {
    let mut w = h.split_whitespace();
    let r = Rate {
        limit: w.next()?.parse().ok()?,
        remaining: w.next()?.parse().ok()?,
        reset: w.next()?.parse().ok()?,
    };
    (w.next().is_none() && r.limit > 0).then_some(r)
}

/// An ETag as GitHub sends it (`W/"<hex>"` or `"<hex>"`): only such a value is sent back, so that
/// nothing GitHub answers can add a line to curl's config.
pub fn valid_etag(e: &str) -> bool {
    let inner = e.strip_prefix("W/").unwrap_or(e);
    (3..=200).contains(&inner.len())
        && inner.starts_with('"')
        && inner.ends_with('"')
        && inner.get(1..inner.len() - 1).is_some_and(|x| {
            x.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_+=/.:".contains(c))
        })
}

/// At most this many answers are remembered (each run asked about is one): past it, all are
/// forgotten and asked for again.
const MEMO_MAX: usize = 512;

/// What runyard-scout remembers of GitHub's answers between its looks, in its memory only (nothing
/// of it is written to a file):
///
/// - each answer with its ETag. The next request for the same path sends the ETag
///   (`If-None-Match`), and GitHub answers 304 without a body when nothing changed. A 304 to a
///   request with a token does not count against the rate limit (GitHub's REST API best
///   practices), and most looks find nothing changed;
/// - the rate limit as the last answer told it, and how many answers counted since
///   [`Memo::start_look`], for the pace of the looks ([`paced`]).
#[derive(Default)]
pub struct Memo {
    answers: std::sync::Mutex<BTreeMap<String, (String, serde_json::Value)>>,
    /// A fingerprint of the token each owner's answers were had with: an answer is kept for
    /// that token only.
    tokens: std::sync::Mutex<BTreeMap<String, u64>>,
    rate: std::sync::Mutex<Option<Rate>>,
    /// The last pause GitHub asked for: (Unix time of its end, its length in seconds).
    pause: std::sync::Mutex<Option<(i64, i64)>>,
    counted: std::sync::atomic::AtomicU32,
}

impl Memo {
    fn key(owner: &str, path: &str) -> String {
        format!("{owner} {path}")
    }

    fn etag(&self, owner: &str, path: &str) -> Option<String> {
        let a = self.answers.lock().ok()?;
        a.get(&Self::key(owner, path)).map(|x| x.0.clone())
    }

    fn kept(&self, owner: &str, path: &str) -> Option<serde_json::Value> {
        let a = self.answers.lock().ok()?;
        a.get(&Self::key(owner, path)).map(|x| x.1.clone())
    }

    fn keep(&self, owner: &str, path: &str, etag: &str, v: &serde_json::Value) {
        let Ok(mut a) = self.answers.lock() else {
            return;
        };
        let key = Self::key(owner, path);
        if !valid_etag(etag) {
            a.remove(&key);
            return;
        }
        if a.len() >= MEMO_MAX && !a.contains_key(&key) {
            a.clear();
        }
        a.insert(key, (etag.to_string(), v.clone()));
    }

    fn forget(&self, owner: &str, path: &str) {
        if let Ok(mut a) = self.answers.lock() {
            a.remove(&Self::key(owner, path));
        }
    }

    /// The owner's token is `token` now: if it is another one than before, what was kept for
    /// the owner is forgotten, so that everything is asked for in full with the new token (its
    /// expiry comes with a full answer).
    fn token_is(&self, owner: &str, token: &str) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        token.hash(&mut h);
        let now = h.finish();
        let Ok(mut t) = self.tokens.lock() else {
            return;
        };
        if t.insert(owner.to_string(), now)
            .is_some_and(|was| was != now)
            && let Ok(mut a) = self.answers.lock()
        {
            let mine = format!("{owner} ");
            a.retain(|k, _| !k.starts_with(&mine));
        }
    }

    /// The rate limit as GitHub last told it.
    pub fn rate(&self) -> Option<Rate> {
        self.rate.lock().ok().and_then(|r| *r)
    }

    fn note_rate(&self, r: Rate) {
        if let Ok(mut m) = self.rate.lock() {
            *m = Some(r);
        }
    }

    /// GitHub asked for a pause at `now`: for the seconds it gave (`retry-after`), else for a
    /// minute, and twice as long each time it asks again soon after the last one. The answers of
    /// requests that were under way together make one pause.
    fn pause(&self, given: Option<i64>, now: i64) {
        let Ok(mut p) = self.pause.lock() else {
            return;
        };
        let last = p.filter(|(until, _)| now < until + PAUSE_AGAIN_SECS);
        let under_way = last.filter(|(until, len)| now < *until && *until - now <= *len);
        let secs = match (given, under_way, last) {
            (Some(s), Some((until, _)), _) => s.max(until - now),
            (Some(s), None, _) => s,
            (None, Some(_), _) => return,
            (None, None, Some((_, len))) => len * 2,
            (None, None, None) => 0,
        };
        // without a time from GitHub at least a minute; an hour at most (its limits last no longer)
        let least = if given.is_some() { 1 } else { 60 };
        let secs = secs.clamp(least, 3600);
        *p = Some((now + secs, secs));
    }

    /// When the pause GitHub asked for ends, if it is not over (a clock set back does not make it
    /// longer than it was).
    pub fn paused(&self, now: i64) -> Option<i64> {
        let p = self.pause.lock().ok().and_then(|p| *p)?;
        (now < p.0 && p.0 - now <= p.1).then_some(p.0)
    }

    /// A look starts: the answers that count are counted from here.
    pub fn start_look(&self) {
        self.counted.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// The answers since [`Memo::start_look`] that count against the rate limit (every answer
    /// but a 304).
    pub fn counted(&self) -> u32 {
        self.counted.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// GitHub asking for a pause again this soon after the last one ended (seconds) makes the next one
/// longer ([`Memo::pause`]).
const PAUSE_AGAIN_SECS: i64 = 600;

/// The API through curl, with the token from tokens_dir().
pub struct Curl {
    pub dir: PathBuf,
    /// No request is started after this: the rest of a look waits for the next one (each request
    /// takes at most 10 s, so a look ends by the deadline plus 10 s; runyard-scout's watchdog).
    pub until: Option<std::time::Instant>,
    /// runyard-scout's memory of the answers and of the rate limit; None for a single request.
    pub memo: Option<std::sync::Arc<Memo>>,
}

/// A path for the API: only the characters our requests use, so it is safe in curl's config.
fn safe_path(p: &str) -> bool {
    p.starts_with('/')
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-?=&,".contains(c))
}

/// curl's output taken apart: the body, then the lines its `write-out` adds ([`write_out`]).
#[derive(Debug, PartialEq, Eq)]
pub struct Answer<'a> {
    pub body: &'a str,
    /// `github-authentication-token-expiration`; None when the line is missing.
    pub expiry: Option<&'a str>,
    pub etag: &'a str,
    pub rate: Option<Rate>,
    /// `retry-after`, in seconds.
    pub retry_after: Option<i64>,
    /// 0: no HTTP answer.
    pub status: u16,
}

/// What curl writes after the body: one line per header asked for, then the status.
fn write_out() -> String {
    format!(
        "\\n{EXPIRY_MARK}%header{{github-authentication-token-expiration}}\\n{ETAG_MARK}%header{{etag}}\\n{RATE_MARK}%header{{x-ratelimit-limit}} %header{{x-ratelimit-remaining}} %header{{x-ratelimit-reset}}\\n{RETRY_MARK}%header{{retry-after}}\\n%{{http_code}}"
    )
}

/// The last line of `rest` when it starts with `mark`: what is before it, and the line's value.
fn cut<'a>(rest: &'a str, mark: &str) -> (&'a str, Option<&'a str>) {
    match rest.rsplit_once(&format!("\n{mark}")) {
        Some((b, v)) if !v.contains('\n') => (b, Some(v.trim())),
        _ => (rest, None),
    }
}

pub fn split_answer(out: &str) -> Answer<'_> {
    let (rest, code) = out.rsplit_once('\n').unwrap_or(("", out));
    let status: u16 = code.trim().parse().unwrap_or(0);
    let (rest, retry) = cut(rest, RETRY_MARK);
    let (rest, rate) = cut(rest, RATE_MARK);
    let (rest, etag) = cut(rest, ETAG_MARK);
    let (body, expiry) = cut(rest, EXPIRY_MARK);
    Answer {
        body,
        expiry,
        etag: etag.unwrap_or(""),
        rate: rate.and_then(parse_rate),
        retry_after: retry.and_then(|s| s.parse().ok()).filter(|s| *s >= 0),
        status,
    }
}

/// Whether the answer is GitHub's secondary rate limit, and the seconds it asks to wait, if it
/// says. In the order of GitHub's documentation: `retry-after` first; then the hour's count, used
/// up only when none is left; any other limit is a secondary one.
fn pause_asked(a: &Answer) -> Option<Option<i64>> {
    if !matches!(a.status, 403 | 429) {
        return None;
    }
    if a.retry_after.is_some() {
        return Some(a.retry_after);
    }
    let body = a.body.to_ascii_lowercase();
    if a.rate.is_some_and(|r| r.remaining == 0) {
        return None;
    }
    let limit = a.status == 429
        || body.contains("secondary rate limit")
        || (body.contains("rate limit") && a.rate.is_some());
    limit.then_some(None)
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
        self.ask(&base, &token, owner, path)
    }
}

impl Curl {
    /// One GET of `base``path` with the owner's token, through curl.
    fn ask(
        &self,
        base: &str,
        token: &str,
        owner: &str,
        path: &str,
    ) -> Result<serde_json::Value, ApiError> {
        let memo = self.memo.as_deref();
        // GitHub asked for a pause: requests made in it would make it longer
        if memo.is_some_and(|m| m.paused(now_epoch()).is_some()) {
            return Err(ApiError::Pause);
        }
        // only the reserve is left: it is not asked for (the count is the user's, see Rate)
        if memo
            .and_then(Memo::rate)
            .is_some_and(|r| r.spent(now_epoch()))
        {
            return Err(ApiError::RateLimited);
        }
        if let Some(m) = memo {
            m.token_is(owner, token);
        }
        let condition = memo
            .and_then(|m| m.etag(owner, path))
            .filter(|e| valid_etag(e))
            .map(|e| format!("header = \"If-None-Match: {}\"\n", e.replace('"', "\\\"")))
            .unwrap_or_default();
        let config = format!(
            "silent\nshow-error\nconnect-timeout = 5\nmax-time = 10\nheader = \"Authorization: Bearer {token}\"\nheader = \"Accept: application/vnd.github+json\"\nheader = \"X-GitHub-Api-Version: 2022-11-28\"\n{condition}url = \"{base}{path}\"\nwrite-out = \"{}\"\n",
            write_out()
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
        let a = split_answer(&out);
        if a.status == 200
            && let Some(e) = a.expiry
        {
            note_expiry(&expiry_dir(), owner, e);
        }
        if !o.status.success() || a.status == 0 {
            let err = String::from_utf8_lossy(&o.stderr);
            return Err(ApiError::Unreachable(
                err.lines().next().unwrap_or("no answer").trim().to_string(),
            ));
        }
        let pause = pause_asked(&a);
        if let (Some(given), Some(m)) = (pause, memo) {
            m.pause(given, now_epoch());
        }
        let Some(memo) = memo else {
            if pause.is_some() {
                return Err(ApiError::Pause);
            }
            return classify(owner, path, a.status, a.body);
        };
        if let Some(r) = a.rate {
            memo.note_rate(r);
        }
        if a.status == 304 {
            // nothing changed since the answer kept; one sent without a condition never is 304
            return memo.kept(owner, path).ok_or(ApiError::Http {
                path: path.into(),
                status: 304,
            });
        }
        memo.counted
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if pause.is_some() {
            // the answer kept is as good as before: the request was refused, not answered
            return Err(ApiError::Pause);
        }
        let v = classify(owner, path, a.status, a.body);
        match &v {
            Ok(v) => memo.keep(owner, path, a.etag, v),
            Err(_) => memo.forget(owner, path),
        }
        v
    }
}

/// Precedes the token's expiry (a response header) in curl's output.
const EXPIRY_MARK: &str = "runyard-token-expiry:";
/// Precede the answer's ETag, the rate limit and `retry-after` there.
const ETAG_MARK: &str = "runyard-etag:";
const RATE_MARK: &str = "runyard-rate:";
const RETRY_MARK: &str = "runyard-retry-after:";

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

/// Why a group's queue is not known.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Unknown {
    pub why: String,
    /// Unix time GitHub was asked.
    pub at: i64,
    /// GitHub would say the same again (ApiError::lasting): asked again after REFUSED_SECS.
    #[serde(default)]
    pub lasting: bool,
}

/// GitHub is asked again about a repository it refused to tell of (deleted, renamed, or out of the
/// token's reach) after this many seconds, not at every look: its best practices ask for that.
pub const REFUSED_SECS: i64 = 600;

/// What runyard-scout last learned, for the seat queue and status.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct State {
    /// Unix time of the look.
    pub at: i64,
    /// Need per runner group (seats::group), for those whose repositories could be asked.
    pub groups: BTreeMap<String, Need>,
    /// owner/repo per runner group, for status.
    #[serde(default)]
    pub repos: BTreeMap<String, String>,
    /// Groups whose queue GitHub does not tell, while others' is known: only their runners get
    /// seats by turns.
    #[serde(default)]
    pub unknown: BTreeMap<String, Unknown>,
    /// Why the demand is unknown as a whole and all seats go by turns, if so.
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
    /// The read token's rate limit as GitHub last told it.
    #[serde(default)]
    pub rate: Option<Rate>,
    /// When, in the last day, the rate limit was found used up (Unix times).
    #[serde(default)]
    pub limited_at: Vec<i64>,
    /// When the pause GitHub asked for ends (Unix time; its secondary rate limit), if one was
    /// under way after this look.
    #[serde(default)]
    pub paused_until: Option<i64>,
}

/// A look older than this is not used: seats go by turns again.
pub const FRESH_SECS: i64 = 90;

/// While the rate limit is used up, or GitHub asked for a pause, an idle runner keeps its seat this long before it gives it
/// up by turns (seconds; 30 otherwise). Nothing is known of the queue then, for up to an hour,
/// so every runner that goes offline may be the one GitHub is handing a job to
/// (runyard_scheduler::seats::HANDOFF): fewer, longer turns leave fewer such moments.
pub const LIMITED_DWELL: u64 = 120;

impl State {
    /// Seats go by turns because the rate limit is used up.
    pub fn rate_limited(&self) -> bool {
        self.fallback
            .as_deref()
            .is_some_and(|f| f.contains(USED_UP))
    }

    /// Seats go by turns because GitHub asked for a pause that outlasts the last answers: when it
    /// ends. For the look that follows it, a little longer than the pause itself.
    fn paused(&self, now: i64) -> Option<i64> {
        self.paused_until
            .filter(|u| now >= self.at - 5 && now < u + 60 && self.fresh(now).is_none())
    }

    /// Nothing is known of the queue, and GitHub is not asked for a while: an idle runner keeps
    /// its seat for [`LIMITED_DWELL`].
    pub fn long_turns(&self, now: i64) -> bool {
        self.rate_limited() || self.paused(now).is_some()
    }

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
        let mut groups = self.groups.clone();
        for g in self.unknown.keys() {
            groups.insert(
                g.clone(),
                Need {
                    unknown: true,
                    ..Need::default()
                },
            );
        }
        runyard_scheduler::fresh::classify(Some((groups, age)), FRESH_SECS as u64).fresh()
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
/// so that one slow or failing repository does not take the demand of all the others away. One
/// whose queue stays unknown is named in State::unknown, and the others' demand still counts;
/// only when none is known, or the rate limit is used up, is the demand unknown as a whole
/// (State::fallback).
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
        // GitHub refused to tell of it a moment ago, and would again
        if let Some(u) = prev
            .and_then(|p| p.unknown.get(g))
            .filter(|u| u.lasting && now >= u.at && now - u.at < REFUSED_SECS)
        {
            st.unknown.insert(g.clone(), u.clone());
            continue;
        }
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
    let limited = unknown.values().any(|e| *e == ApiError::RateLimited);
    for (g, e) in unknown {
        // only a passing failure (GitHub not reached, a pause, or its own error) keeps the last answer: a
        // token GitHub rejects, or none, means turns at once
        let passing = match &e {
            ApiError::Unreachable(_) | ApiError::Pause => true,
            ApiError::Http { status, .. } => *status >= 500,
            _ => false,
        };
        let lasting = e.lasting();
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
            None => {
                let u = Unknown {
                    why: e,
                    at: now,
                    lasting,
                };
                st.unknown.insert(g, u);
            }
        }
    }
    if !st.unknown.is_empty() && (limited || st.groups.is_empty()) {
        let mut failed: Vec<&str> = vec![];
        for u in st.unknown.values() {
            if !failed.contains(&u.why.as_str()) {
                failed.push(&u.why);
            }
        }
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

/// The most hosts a [`Share`] can name.
pub const MOST_HOSTS: u32 = 64;

/// A host's place among the hosts that share GitHub's rate limit (the setting github-share, k/N;
/// `sync` writes it from the hosts of the declaration). The hosts neither talk to each other nor
/// have one that decides: each knows only its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Share {
    /// From 0.
    place: u32,
    hosts: u32,
}

impl Share {
    pub fn parse(v: &str) -> Option<Share> {
        let (k, n) = v.trim().split_once('/')?;
        let (k, n): (u32, u32) = (k.parse().ok()?, n.parse().ok()?);
        (1..=MOST_HOSTS).contains(&n).then_some(())?;
        (1..=n).contains(&k).then_some(())?;
        Some(Share {
            place: k - 1,
            hosts: n,
        })
    }

    /// The setting of this host's file; None: auto (also when it does not read).
    pub fn of(conf: &Conf) -> Option<Share> {
        Share::parse(conf.values.get("RUNYARD_GITHUB_SHARE")?)
    }
}

/// Of what the rate limit still allows before GitHub starts the count again, the part one host
/// plans to use: an Nth for N hosts, and never more than a quarter (the user's other tools take
/// from the same limit). The plan is made again after every look, from what is then left, so
/// hosts that share a limit each slow down as it shrinks, and what an idle host does not use is
/// left to the others.
fn part(share: Option<Share>) -> f64 {
    1.0 / f64::from(share.map_or(4, |s| s.hosts.max(4)))
}

/// The intervals between the looks of a host that knows its place, so that the hosts' looks fall
/// between each other.
const STEPS: [f64; 6] = [15.0, 20.0, 30.0, 40.0, 60.0, FULL_SECS];

/// Seconds from `now` (Unix time) to the next look, for looks `every` so many seconds: with a
/// place k of N, the next time that is k/N into an interval counted on the clock, the interval
/// being the next longer of [`STEPS`]. Hosts with the same interval so look one after the other,
/// also after an interval changed or a host started again. Never past the longest step.
pub fn next_in(share: Option<Share>, every: f64, now: f64) -> f64 {
    let (Some(s), Some(step)) = (share, STEPS.into_iter().find(|t| *t >= every)) else {
        return every;
    };
    let at = f64::from(s.place) * step / f64::from(s.hosts);
    let wait = step - (now - at).rem_euclid(step);
    // too soon after this look: the time after that one, while the answers stay fresh until then
    if wait < step / 2.0 && wait + step <= FULL_SECS {
        wait + step
    } else {
        wait
    }
}

/// Seconds between looks while every seat of the host has a job: whatever is queued, no seat
/// could take it. Not longer, so that the answers stay fresh, and a seat that became free
/// unnoticed waits no longer than this.
pub const FULL_SECS: f64 = (FRESH_SECS - 10) as f64;

/// Seconds until the next look, when the last one took `counted` answers that count against the
/// rate limit: `base` ([`interval`]), or longer, so that looks like it, until the count starts
/// again, stay within this host's part of what is left ([`part`], without the reserve).
/// Never past FRESH_SECS - 10, as `interval`; a look whose answers were all "nothing changed"
/// costs nothing and keeps the base.
pub fn paced(base: f64, counted: u32, rate: Option<Rate>, share: Option<Share>, now: i64) -> f64 {
    let cap = ((FRESH_SECS - 10) as f64).max(base);
    let Some(r) = rate.filter(|r| counted > 0 && now < r.reset) else {
        return base;
    };
    let budget = r.remaining.saturating_sub(r.reserve()) as f64 * part(share);
    let left = (r.reset - now).min(3600) as f64;
    if budget < 1.0 {
        return cap;
    }
    (f64::from(counted) * left / budget).clamp(base, cap)
}

/// Seconds until GitHub is asked again after the rate limit was used up: when the count starts
/// again (and 5 s), at least a minute and at most an hour; 10 minutes when GitHub did not say.
pub fn after_limit(rate: Option<Rate>, now: i64) -> f64 {
    match rate {
        Some(r) => (r.reset - now + 5).clamp(60, 3600) as f64,
        None => 600.0,
    }
}

/// The times of the last day at which the rate limit was found used up, with `now` added when
/// this look found it so and the one before did not.
pub fn limited_times(prev: Option<&State>, limited: bool, now: i64) -> Vec<i64> {
    let mut v: Vec<i64> = prev
        .map(|p| p.limited_at.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|t| now - t < 86400 && *t <= now)
        .collect();
    if limited && !prev.is_some_and(State::rate_limited) {
        v.push(now);
    }
    v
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
    if let Some(until) = st.paused(now).filter(|_| !st.rate_limited()) {
        return (
            format!(
                "by turns: an idle runner gives its seat up after {LIMITED_DWELL} s; queued jobs unknown: {} (GitHub is asked again in {} s)",
                ApiError::Pause,
                (until - now).max(0)
            ),
            true,
        );
    }
    if let Some(f) = &st.fallback {
        let problem = !f.split("; ").all(|x| x.starts_with("no read token"));
        if st.rate_limited() {
            let again = match st.rate {
                Some(r) if r.reset > now => format!(
                    "GitHub counts again in {} min, and is asked then",
                    (r.reset - now + 59) / 60
                ),
                _ => "GitHub is asked again within 10 min".into(),
            };
            return (
                format!(
                    "by turns: an idle runner gives its seat up after {LIMITED_DWELL} s; queued jobs unknown: {f} ({again}; the limit is shared by every host and tool that uses a token of the same user)"
                ),
                problem,
            );
        }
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
    // the repositories GitHub does not tell of: only their runners take turns
    let unknown: Vec<String> = st
        .unknown
        .iter()
        .map(|(g, u)| {
            let repo = st.repos.get(g).cloned().unwrap_or_else(|| g.clone());
            let again = if u.lasting {
                format!("; asked again every {} min", REFUSED_SECS / 60)
            } else {
                String::new()
            };
            format!("{repo} ({}{again})", u.why)
        })
        .collect();
    let unknown = if unknown.is_empty() {
        String::new()
    } else {
        format!(
            "; queued jobs unknown, so seats go by turns for: {}",
            unknown.join("; ")
        )
    };
    // as with the whole demand: a missing token is no problem by itself
    let refused = st
        .unknown
        .values()
        .any(|u| !u.why.starts_with("no read token"));
    let left = match st.rate {
        Some(r) if r.reset > now => format!(
            "; {} of {} requests left to the read token's user until GitHub counts again",
            r.remaining, r.limit
        ),
        _ => String::new(),
    };
    let limited = st
        .limited_at
        .iter()
        .filter(|t| now - **t < 86400 && **t <= now)
        .count();
    let used_up = if limited == 0 {
        String::new()
    } else {
        format!(
            "; the read token's rate limit was used up {limited} time(s) in the last 24 hours, and seats went by turns until GitHub counted again (the limit is shared by every host and tool that uses a token of the same user)"
        )
    };
    (
        format!(
            "to the repositories whose jobs are queued (GitHub asked {age} s ago{left}): {}{late}{unknown}{used_up}",
            waiting.join("; ")
        ),
        limited > 0 || refused,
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
                unknown: false,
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
    fn one_repository_github_does_not_tell_of_leaves_the_others_known() {
        let (paper, gone) = ("runyard-runner@acme.paper", "runyard-runner@acme.gone");
        let ask = "/repos/acme/gone/actions/runs?status=queued&per_page=10";
        let mut m = BTreeMap::new();
        m.insert(paper.to_string(), served());
        m.insert(
            gone.to_string(),
            Served {
                repo: "gone".into(),
                ..served()
            },
        );
        let api = |answer: Option<Result<serde_json::Value, ApiError>>| Fake {
            answers: answer.into_iter().map(|a| (ask.to_string(), a)).collect(),
            asked: Asked::new(vec![]),
        };
        let asked = |a: &Fake| a.asked.borrow().iter().any(|p| p == ask);
        let mut cache = GroupCache::default();
        for (status, why) in [
            (404, "or the repository is gone"),
            (301, "the repository was renamed or transferred"),
        ] {
            let refused = classify("acme", ask, status, "");
            let st = look(&api(Some(refused)), &m, &mut cache, 100, None);
            assert_eq!(st.fallback, None, "{status}");
            let known = st.fresh(100).unwrap();
            assert!(!known[paper].unknown && known[gone].unknown, "{status}");
            let (line, problem) = summary(Some(&st), 100, None);
            assert!(
                problem
                    && line.starts_with("to the repositories whose jobs are queued")
                    && line.contains("seats go by turns for: acme/gone (GitHub answered")
                    && line.contains(why)
                    && line.contains("asked again every 10 min"),
                "{line}"
            );
            // not asked again at once, and still unknown; asked after a while, and known again
            let a = api(None);
            let st = look(&a, &m, &mut cache, 99 + REFUSED_SECS, Some(&st));
            assert!(!asked(&a) && st.unknown.contains_key(gone));
            let st = look(&a, &m, &mut cache, 100 + REFUSED_SECS, Some(&st));
            assert!(asked(&a) && st.unknown.is_empty() && st.groups.contains_key(gone));
        }
        // the rate limit is the user's, not one repository's: nothing is taken as known
        let limited = api(Some(Err(ApiError::RateLimited)));
        let st = look(&limited, &m, &mut cache, 100, None);
        assert!(st.rate_limited() && st.fresh(100).is_none());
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
        // once r1's last answer is too old, its queue is unknown, and only its runners take turns
        let third = look(
            &one_down,
            &m,
            &mut GroupCache::default(),
            200,
            Some(&second),
        );
        let r1_unknown = |st: &State, now: i64| {
            assert_eq!(st.fallback, None);
            assert!(!st.groups.contains_key("runyard-runner@acme.r1"));
            assert!(
                st.unknown["runyard-runner@acme.r1"]
                    .why
                    .contains("timed out")
            );
            // GitHub may answer at the next look: asked again then
            assert!(!st.unknown["runyard-runner@acme.r1"].lasting);
            let known = st.fresh(now).unwrap();
            assert_eq!(known.len(), 3);
            assert!(known.iter().all(|(g, n)| n.unknown == g.ends_with(".r1")));
        };
        r1_unknown(&third, 200);
        // without an earlier answer: unknown at once
        let alone = look(&one_down, &m, &mut GroupCache::default(), 150, None);
        r1_unknown(&alone, 150);
        // a token GitHub rejects is no passing failure: the last answer is not kept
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
        assert!(!fourth.groups.contains_key("runyard-runner@acme.r1"));
        assert!(fourth.late.is_empty());
        assert!(
            fourth.unknown["runyard-runner@acme.r1"]
                .why
                .contains("rejected")
        );
        assert!(fourth.fresh(150).unwrap()["runyard-runner@acme.r1"].unknown);
        // rejected for every repository: nothing is known, and all seats go by turns
        let r1 = BTreeMap::from([(
            "runyard-runner@acme.r1".to_string(),
            m["runyard-runner@acme.r1"].clone(),
        )]);
        let all = look(&rejected, &r1, &mut GroupCache::default(), 150, None);
        assert!(all.fresh(150).is_none());
        assert!(all.fallback.is_some_and(|f| f.contains("rejected")));
    }

    // ---- the rate limit: answers remembered, the pace of the looks ----------------------------

    #[test]
    fn curl_output_is_taken_apart() {
        let out = "{\"a\": 1}\nrunyard-token-expiry:2026-12-31 09:00:00 UTC\nrunyard-etag:W/\"abc\"\nrunyard-rate:5000 4321 1797781864\n200";
        assert_eq!(
            split_answer(out),
            Answer {
                body: "{\"a\": 1}",
                expiry: Some("2026-12-31 09:00:00 UTC"),
                etag: "W/\"abc\"",
                rate: Some(Rate {
                    limit: 5000,
                    remaining: 4321,
                    reset: 1797781864
                }),
                retry_after: None,
                status: 200,
            }
        );
        // nothing changed: no body, and the headers a 304 carries
        let a = split_answer(
            "\nrunyard-token-expiry:\nrunyard-etag:W/\"abc\"\nrunyard-rate:5000 4321 1797781864\n304",
        );
        assert_eq!((a.body, a.expiry, a.status), ("", Some(""), 304));
        // an answer without these headers (not GitHub's): empty values, no rate
        let a = split_answer("{}\nrunyard-token-expiry:\nrunyard-etag:\nrunyard-rate:  \n200");
        assert_eq!((a.body, a.etag, a.rate, a.status), ("{}", "", None, 200));
        // no HTTP answer at all
        assert_eq!(split_answer("").status, 0);
    }

    #[test]
    fn rate_and_etag_are_read_strictly() {
        assert_eq!(parse_rate("5000 0 10").map(|r| r.remaining), Some(0));
        assert_eq!(parse_rate("5000 10"), None);
        assert_eq!(parse_rate("5000 10 x"), None);
        assert_eq!(parse_rate("0 0 0"), None);
        assert_eq!(parse_rate("5000 10 20 30"), None);
        assert!(valid_etag("W/\"e6ca171377cd2de70527505f9def3f97\""));
        assert!(valid_etag("\"e6ca\""));
        // what could add a line or a second header to curl's config is never sent back
        for bad in [
            "",
            "e6ca",
            "W/\"\"",
            "\"a\"b\"",
            "\"a\nurl = x\"",
            "\"a\\\"",
            "\"a b\"",
        ] {
            assert!(!valid_etag(bad), "{bad:?}");
        }
        let r = Rate {
            limit: 5000,
            remaining: 250,
            reset: 100,
        };
        assert_eq!(r.reserve(), 250);
        assert!(r.spent(99));
        // GitHub counts again from `reset`
        assert!(!r.spent(100));
        assert!(
            !Rate {
                remaining: 251,
                ..r
            }
            .spent(99)
        );
    }

    #[test]
    fn looks_slow_down_as_the_rate_limit_runs_low() {
        let rate = |remaining, reset| {
            Some(Rate {
                limit: 5000,
                remaining,
                reset,
            })
        };
        // nothing counted (every answer said "nothing changed"), or nothing known: the base
        assert_eq!(paced(15.0, 0, rate(300, 3600), None, 0), 15.0);
        assert_eq!(paced(15.0, 10, None, None, 0), 15.0);
        // GitHub counts again already: the base
        assert_eq!(paced(15.0, 10, rate(0, 100), None, 100), 15.0);
        // plenty left for looks that cost little: the base
        assert_eq!(paced(15.0, 2, rate(5000, 3600), None, 0), 15.0);
        // 10 answers a look, 1,250 left of which 250 are the reserve, a quarter of the rest this
        // host's, 30 minutes to go: 10 * 1800 / 250 = 72 s
        assert_eq!(paced(15.0, 10, rate(1250, 1800), None, 0), 72.0);
        // only the reserve left: as slow as a look may be
        assert_eq!(paced(15.0, 10, rate(250, 1800), None, 0), 80.0);
        assert_eq!(paced(15.0, 10, rate(0, 1800), None, 0), 80.0);
        // never faster than the base, never slower than a look may be
        for counted in [1, 7, 40, 400] {
            for remaining in [0, 100, 251, 600, 2500, 5000] {
                for left in [1, 60, 900, 3600] {
                    let s = paced(15.0, counted, rate(remaining, left), None, 0);
                    assert!(
                        (15.0..=80.0).contains(&s),
                        "{counted} {remaining} {left}: {s}"
                    );
                }
            }
        }
    }

    /// Hosts that share one user's limit, each asking as [`paced`] and [`next_in`] say, with
    /// every answer counting (the worst case: something changes in every look), for an hour:
    /// how many looks there were, or when only the reserve was left.
    fn an_hour_of(hosts: u32, cost: u32, told: bool) -> Result<u32, f64> {
        let limit = 5000u64;
        let mut remaining = limit;
        let mut looks = 0;
        let mut next = vec![0.0f64; hosts as usize];
        for now in (0..3600).map(f64::from) {
            for (k, n) in next.iter_mut().enumerate().filter(|(_, n)| **n <= now) {
                let share = told.then(|| Share::parse(&format!("{}/{hosts}", k + 1)).unwrap());
                let r = Rate {
                    limit,
                    remaining,
                    reset: 3600,
                };
                if r.spent(now as i64) {
                    return Err(now);
                }
                remaining = remaining.saturating_sub(u64::from(cost));
                looks += 1;
                let seen = Rate { remaining, ..r };
                let every = paced(15.0, cost, Some(seen), share, now as i64);
                *n = now + next_in(share, every, now);
            }
        }
        Ok(looks)
    }

    /// The limit is not used up before GitHub counts again. Without the pace, 4 hosts at 10
    /// answers every 15 s would ask 9,600 times an hour of 5,000 (2 hosts with 5 repositories
    /// each used it up every hour).
    #[test]
    fn hosts_that_share_a_limit_do_not_use_it_up() {
        for hosts in 1..=4 {
            assert!(an_hour_of(hosts, 10, false).is_ok(), "{hosts} hosts");
        }
        for hosts in 1..=8 {
            let r = an_hour_of(hosts, 10, true);
            assert!(r.is_ok(), "{hosts} hosts that know their number: {r:?}");
        }
    }

    #[test]
    fn a_share_is_a_place_among_hosts() {
        let s = Share::parse("2/4").unwrap();
        assert_eq!((s.place, s.hosts), (1, 4));
        for bad in [
            "", "auto", "0/4", "5/4", "1/0", "1/65", "1", "a/b", "-1/4", "1/4/2",
        ] {
            assert_eq!(Share::parse(bad), None, "{bad}");
        }
        // four hosts or fewer, or not told: a quarter
        assert_eq!(part(None), 0.25);
        assert_eq!(part(Share::parse("1/1")), 0.25);
        assert_eq!(part(Share::parse("3/4")), 0.25);
        assert_eq!(part(Share::parse("3/8")), 0.125);
    }

    #[test]
    fn hosts_look_one_after_the_other() {
        // not told its place: just the interval
        assert_eq!(next_in(None, 17.0, 1003.0), 17.0);
        let next =
            |k: u32, every, now: f64| now + next_in(Share::parse(&format!("{k}/4")), every, now);
        // the same interval, last looks at any time: 5 s apart within the 20
        for start in [1000.0, 1003.5, 1011.0, 1019.0] {
            let mut at: Vec<f64> = (1..=4).map(|k| next(k, 17.0, start) % 20.0).collect();
            at.sort_by(f64::total_cmp);
            assert_eq!(at, [0.0, 5.0, 10.0, 15.0]);
        }
        // on time, the next one is a whole interval away
        assert_eq!(next(2, 15.0, 1203.75), 1218.75);
        // never sooner than half an interval, never later than the answers stay fresh; at the
        // longest step a look may come sooner instead
        for every in [15.0, 16.0, 25.0, 33.0, 55.0, 61.0, 80.0] {
            for k in 1..=8 {
                for now in 0..240 {
                    let s = next_in(Share::parse(&format!("{k}/8")), every, f64::from(now));
                    let least = match every {
                        e if e > 60.0 => 0.0,
                        e if e > 40.0 => 20.0,
                        e => e / 2.0,
                    };
                    assert!(s > 0.0 && s >= least && s <= 80.0, "{every} {k} {now}: {s}");
                }
            }
        }
    }

    #[test]
    fn after_the_limit_github_is_asked_when_it_counts_again() {
        let r = |reset| {
            Some(Rate {
                limit: 5000,
                remaining: 0,
                reset,
            })
        };
        assert_eq!(after_limit(r(1600), 1000), 605.0);
        // at least a minute, at most an hour (a clock that is off)
        assert_eq!(after_limit(r(1000), 1000), 60.0);
        assert_eq!(after_limit(r(90000), 1000), 3600.0);
        assert_eq!(after_limit(None, 1000), 600.0);
    }

    #[test]
    fn the_times_the_limit_was_used_up_are_kept_for_a_day() {
        let limited = State {
            at: 1000,
            fallback: Some(ApiError::RateLimited.to_string()),
            ..State::default()
        };
        assert!(limited.rate_limited());
        assert!(!State::default().rate_limited());
        // found used up: noted once, not again at each look while it lasts
        assert_eq!(limited_times(None, true, 1000), vec![1000]);
        let st = State {
            limited_at: vec![1000],
            ..limited.clone()
        };
        assert_eq!(limited_times(Some(&st), true, 1600), vec![1000]);
        // back, and used up again later: a second time
        let back = State {
            fallback: None,
            ..st.clone()
        };
        assert_eq!(limited_times(Some(&back), false, 2000), vec![1000]);
        assert_eq!(limited_times(Some(&back), true, 5000), vec![1000, 5000]);
        // forgotten after a day
        assert!(limited_times(Some(&back), false, 1000 + 86400).is_empty());
    }

    #[test]
    fn status_says_what_the_rate_limit_did() {
        let rate = Some(Rate {
            limit: 5000,
            remaining: 4321,
            reset: 1900,
        });
        let fine = State {
            at: 1000,
            rate,
            ..State::default()
        };
        assert_eq!(
            summary(Some(&fine), 1010, None),
            (
                "to the repositories whose jobs are queued (GitHub asked 10 s ago; 4321 of 5000 requests left to the read token's user until GitHub counts again): no job queued".into(),
                false
            )
        );
        // used up within the last day: a warning, also after it is back
        let was = State {
            limited_at: vec![500, 900],
            ..fine.clone()
        };
        let (line, problem) = summary(Some(&was), 1010, None);
        assert!(problem);
        assert!(
            line.ends_with("no job queued; the read token's rate limit was used up 2 time(s) in the last 24 hours, and seats went by turns until GitHub counted again (the limit is shared by every host and tool that uses a token of the same user)"),
            "{line}"
        );
        assert!(!summary(Some(&was), 900 + 86400, None).0.contains("used up"));
        // used up now: longer turns, and when GitHub is asked again
        let now_limited = State {
            fallback: Some(ApiError::RateLimited.to_string()),
            rate: Some(Rate {
                limit: 5000,
                remaining: 0,
                reset: 1900,
            }),
            ..fine
        };
        assert_eq!(
            summary(Some(&now_limited), 1010, None),
            (
                "by turns: an idle runner gives its seat up after 120 s; queued jobs unknown: GitHub's rate limit for the read token is used up (GitHub counts again in 15 min, and is asked then; the limit is shared by every host and tool that uses a token of the same user)".into(),
                true
            )
        );
    }

    /// A stand-in for api.github.com that does what GitHub does with a conditional request: an
    /// ETag of the body with every 200, a 304 without a body for a matching `If-None-Match`, and
    /// the rate limit's headers, where a 304 does not count.
    struct Github {
        /// Its address.
        at: String,
        /// The body it serves (to change).
        body: std::sync::Arc<Mutex<String>>,
        /// The refusal it sends to every request instead, if any: status line, headers, body.
        refuse: std::sync::Arc<Mutex<Option<(&'static str, &'static str)>>>,
        /// What it saw: (requests, 304s sent).
        seen: std::sync::Arc<Mutex<(u32, u32)>>,
    }

    impl Github {
        fn saw(&self) -> (u32, u32) {
            *self.seen.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    fn github(remaining: u64) -> Github {
        use std::hash::{Hash, Hasher};
        use std::io::{BufRead, BufReader};
        let body = std::sync::Arc::new(Mutex::new(String::from("{\"jobs\": []}")));
        let seen = std::sync::Arc::new(Mutex::new((0u32, 0u32)));
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let at = format!("http://{}", l.local_addr().expect("address"));
        let refuse = std::sync::Arc::new(Mutex::new(None::<(&str, &str)>));
        let (b, n, no) = (body.clone(), seen.clone(), refuse.clone());
        std::thread::spawn(move || {
            let mut remaining = remaining;
            for s in l.incoming().flatten() {
                let mut r = BufReader::new(&s);
                let mut condition = None;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = h.strip_prefix("If-None-Match: ") {
                        condition = Some(v.trim().to_string());
                    }
                }
                let refusal = *no.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some((head, body)) = refusal {
                    n.lock().unwrap_or_else(PoisonError::into_inner).0 += 1;
                    let mut w = &s;
                    let _ = write!(
                        w,
                        "HTTP/1.1 {head}\r\nx-ratelimit-limit: 5000\r\nx-ratelimit-remaining: {remaining}\r\nx-ratelimit-reset: 4102444800\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    continue;
                }
                let body = b.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                body.hash(&mut hash);
                let etag = format!("W/\"{:016x}\"", hash.finish());
                let same = condition.as_deref() == Some(etag.as_str());
                {
                    let mut n = n.lock().unwrap_or_else(PoisonError::into_inner);
                    n.0 += 1;
                    n.1 += u32::from(same);
                }
                if !same {
                    remaining = remaining.saturating_sub(1);
                }
                let rate = format!(
                    "x-ratelimit-limit: 5000\r\nx-ratelimit-remaining: {remaining}\r\nx-ratelimit-reset: 4102444800\r\n"
                );
                let mut w = &s;
                let _ = if same {
                    write!(
                        w,
                        "HTTP/1.1 304 Not Modified\r\netag: {etag}\r\n{rate}Connection: close\r\n\r\n"
                    )
                } else {
                    write!(
                        w,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\netag: {etag}\r\n{rate}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
            }
        });
        Github {
            at,
            body,
            refuse,
            seen,
        }
    }

    /// The stand-in does not look at the token.
    const TOKEN: &str = "not-a-token";

    #[test]
    fn an_answer_that_did_not_change_is_not_asked_for_in_full_again() {
        let gh = github(5000);
        let at = gh.at.clone();
        let memo = std::sync::Arc::new(Memo::default());
        let api = Curl {
            dir: PathBuf::new(),
            until: None,
            memo: Some(memo.clone()),
        };
        let path = "/repos/acme/paper/actions/runs/1/jobs?filter=latest&per_page=100";
        let saw = || gh.saw();
        memo.start_look();
        let first = api.ask(&at, TOKEN, "acme", path);
        assert_eq!(first, Ok(serde_json::json!({"jobs": []})));
        assert_eq!((saw(), memo.counted()), ((1, 0), 1));
        assert_eq!(memo.rate().map(|r| r.remaining), Some(4999));
        // the same again: asked with the ETag, answered 304, the answer kept is given, and it
        // does not count
        memo.start_look();
        assert_eq!(api.ask(&at, TOKEN, "acme", path), first);
        assert_eq!((saw(), memo.counted()), ((2, 1), 0));
        assert_eq!(memo.rate().map(|r| r.remaining), Some(4999));
        // another path or owner has no ETag of its own yet
        assert_eq!(
            api.ask(&at, TOKEN, "acme", "/repos/acme/paper"),
            first.clone()
        );
        assert_eq!(saw(), (3, 1));
        // GitHub's answer changed: the new one, in full, and it is the one kept from now on
        *gh.body.lock().unwrap_or_else(PoisonError::into_inner) = "{\"jobs\": [1]}".into();
        memo.start_look();
        let changed = api.ask(&at, TOKEN, "acme", path);
        assert_eq!(changed, Ok(serde_json::json!({"jobs": [1]})));
        assert_eq!((saw(), memo.counted()), ((4, 1), 1));
        assert_eq!(api.ask(&at, TOKEN, "acme", path), changed);
        assert_eq!(saw(), (5, 2));
        // another token for the owner: asked in full again (the token's expiry comes with a
        // full answer), and kept for the new token
        assert_eq!(api.ask(&at, "another-token", "acme", path), changed);
        assert_eq!(saw(), (6, 2));
        assert_eq!(api.ask(&at, "another-token", "acme", path), changed);
        assert_eq!(saw(), (7, 3));
        // without the memory (a single request, as `runyard token` makes): no condition
        let plain = Curl {
            dir: PathBuf::new(),
            until: None,
            memo: None,
        };
        assert_eq!(plain.ask(&at, TOKEN, "acme", path), changed);
        assert_eq!(saw(), (8, 3));
    }

    #[test]
    fn the_last_of_the_rate_limit_is_not_asked_for() {
        // 252 left of 5,000: one more answer leaves 251, the next the reserve of 250
        let gh = github(252);
        let at = gh.at.clone();
        let memo = std::sync::Arc::new(Memo::default());
        let api = Curl {
            dir: PathBuf::new(),
            until: None,
            memo: Some(memo.clone()),
        };
        let saw = || gh.saw().0;
        assert!(api.ask(&at, TOKEN, "acme", "/repos/acme/a").is_ok());
        assert!(api.ask(&at, TOKEN, "acme", "/repos/acme/b").is_ok());
        assert_eq!((saw(), memo.rate().map(|r| r.remaining)), (2, Some(250)));
        // from here on GitHub is not asked: the request is not made
        assert_eq!(
            api.ask(&at, TOKEN, "acme", "/repos/acme/c"),
            Err(ApiError::RateLimited)
        );
        assert_eq!(saw(), 2);
    }

    // ---- the pause GitHub asks for (its secondary rate limit) ---------------------------------

    #[test]
    fn a_secondary_rate_limit_is_told_from_the_hours_requests_used_up() {
        let asked = |status, body: &str, remaining: Option<u64>, retry: &str| {
            let rate = remaining.map_or(String::new(), |r| format!("5000 {r} 4102444800"));
            let out = format!(
                "{body}\nrunyard-token-expiry:\nrunyard-etag:\nrunyard-rate:{rate}\nrunyard-retry-after:{retry}\n{status}"
            );
            let a = split_answer(&out);
            assert_eq!(a.body, body);
            pause_asked(&a)
        };
        let secondary = "You have exceeded a secondary rate limit";
        let hour = "API rate limit exceeded";
        // the seconds GitHub gives come first
        assert_eq!(asked(403, secondary, Some(4000), "30"), Some(Some(30)));
        assert_eq!(asked(429, "", Some(4000), "30"), Some(Some(30)));
        // none given, or not a number of seconds
        assert_eq!(asked(403, secondary, Some(4000), ""), Some(None));
        assert_eq!(asked(403, secondary, None, "soon"), Some(None));
        assert_eq!(asked(403, hour, Some(4000), ""), Some(None));
        assert_eq!(asked(429, "", Some(4000), "-5"), Some(None));
        // the hour's requests are used up: that waits until GitHub counts again
        assert_eq!(asked(403, hour, Some(0), ""), None);
        assert_eq!(asked(429, hour, Some(0), ""), None);
        assert_eq!(asked(403, hour, None, ""), None);
        // no limit at all
        assert_eq!(asked(403, "Resource not accessible", Some(4000), ""), None);
        assert_eq!(asked(200, hour, Some(4000), "30"), None);
    }

    #[test]
    fn a_pause_lasts_as_long_as_github_says_or_a_minute_and_longer_each_time() {
        let m = Memo::default();
        assert_eq!(m.paused(1000), None);
        // the seconds given, and no longer
        m.pause(Some(7), 1000);
        assert_eq!((m.paused(1006), m.paused(1007)), (Some(1007), None));
        // a clock set back does not make it longer
        assert_eq!(m.paused(900), None);
        // none given: a minute; the other requests under way then do not make it longer
        let m = Memo::default();
        m.pause(None, 1000);
        m.pause(None, 1002);
        assert_eq!(m.paused(1002), Some(1060));
        // asked again soon after: twice as long each time, an hour at most
        let (mut now, mut lengths) = (1060, vec![]);
        for _ in 0..7 {
            m.pause(None, now);
            let until = m.paused(now).unwrap();
            lengths.push(until - now);
            now = until;
        }
        assert_eq!(lengths, [120, 240, 480, 960, 1920, 3600, 3600]);
        // quiet for a while: a minute again
        m.pause(None, now + PAUSE_AGAIN_SECS);
        assert_eq!(
            m.paused(now + PAUSE_AGAIN_SECS),
            Some(now + PAUSE_AGAIN_SECS + 60)
        );
        // what GitHub gives is bounded too
        let m = Memo::default();
        m.pause(Some(1_000_000), 0);
        assert_eq!(m.paused(0), Some(3600));
    }

    #[test]
    fn github_is_not_asked_during_the_pause_it_asked_for() {
        let gh = github(5000);
        let memo = std::sync::Arc::new(Memo::default());
        let api = Curl {
            dir: PathBuf::new(),
            until: None,
            memo: Some(memo.clone()),
        };
        let path = "/repos/acme/a";
        let refuse = |r| *gh.refuse.lock().unwrap_or_else(PoisonError::into_inner) = r;
        let first = api.ask(&gh.at, TOKEN, "acme", path);
        assert!(first.is_ok());
        refuse(Some((
            "403 Forbidden\r\nretry-after: 600",
            "{\"message\": \"You have exceeded a secondary rate limit\"}",
        )));
        assert_eq!(api.ask(&gh.at, TOKEN, "acme", path), Err(ApiError::Pause));
        let left = memo.paused(now_epoch()).unwrap() - now_epoch();
        assert!((590..=600).contains(&left), "{left}");
        // no request is made in the pause, for no owner, though thousands are left
        refuse(None);
        assert_eq!(api.ask(&gh.at, TOKEN, "acme", path), Err(ApiError::Pause));
        assert_eq!(
            api.ask(&gh.at, TOKEN, "other", "/repos/other/b"),
            Err(ApiError::Pause)
        );
        assert_eq!(gh.saw(), (2, 0));
        // over: asked again, and the answer kept from before is still good (304)
        *memo.pause.lock().unwrap_or_else(PoisonError::into_inner) = Some((now_epoch(), 600));
        assert_eq!(api.ask(&gh.at, TOKEN, "acme", path), first);
        assert_eq!(gh.saw(), (3, 1));
    }

    #[test]
    fn in_a_pause_the_last_answers_count_until_they_are_old() {
        struct Pausing;
        impl Api for Pausing {
            fn get(&self, _: &str, _: &str) -> Result<serde_json::Value, ApiError> {
                Err(ApiError::Pause)
            }
        }
        let g = "runyard-runner@acme.paper".to_string();
        let served = BTreeMap::from([(
            g.clone(),
            Served {
                owner: "acme".into(),
                repo: "paper".into(),
                labels: BTreeSet::new(),
            },
        )]);
        let need = Need {
            queued: 2,
            ..Need::default()
        };
        let before = State {
            at: 1000,
            groups: BTreeMap::from([(g.clone(), need.clone())]),
            ..State::default()
        };
        let mut cache = GroupCache::default();
        let mut st = look(&Pausing, &served, &mut cache, 1015, Some(&before));
        st.paused_until = Some(1315);
        assert_eq!(st.fresh(1080).unwrap()[&g], need);
        assert!(!st.long_turns(1080) && !st.rate_limited());
        let (line, problem) = summary(Some(&st), 1080, None);
        assert!(
            !problem && line.contains("GitHub asked for a pause"),
            "{line}"
        );
        // too old to go by: longer turns, and what is waited for
        assert!(st.fresh(1100).is_none() && st.long_turns(1100));
        assert_eq!(
            summary(Some(&st), 1100, None),
            (
                "by turns: an idle runner gives its seat up after 120 s; queued jobs unknown: GitHub asked for a pause (its secondary rate limit: too many requests in a short time) (GitHub is asked again in 215 s)".into(),
                true
            )
        );
        // well over, and no look since: that is runyard-scout's fault, not the pause's
        assert!(!st.long_turns(1400));
        assert!(summary(Some(&st), 1400, None).0.contains("running?"));
        // no earlier answer: unknown at once, but the hour's requests are not used up
        let mut st = look(&Pausing, &served, &mut cache, 1015, None);
        st.paused_until = Some(1075);
        assert!(st.fresh(1015).is_none() && st.long_turns(1015) && !st.rate_limited());
    }
}
