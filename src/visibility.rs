//! Is a repository public? Lab runners must not serve public repositories: anyone can open a
//! pull request from a fork there, and its jobs would run code of their choosing on this host.
//! GitHub-hosted runners are free for public repositories, so nothing is lost by refusing.
use crate::sys;

#[derive(Debug, Clone, PartialEq)]
pub enum Visibility {
    Public,
    /// Private or internal (GitHub answers 404 to a request without credentials).
    NotPublic,
    Unknown(String),
}

/// GitHub answers a request without credentials with 200 only for a public repository.
/// `remaining`: its `x-ratelimit-remaining` header.
pub fn classify(ran: bool, http_code: &str, remaining: &str) -> Visibility {
    match (ran, http_code.trim()) {
        (true, "200") => Visibility::Public,
        (true, "404") => Visibility::NotPublic,
        (true, code) if rate_limited(code, remaining) => Visibility::Unknown(RATE_LIMITED.into()),
        (true, code) => Visibility::Unknown(format!("GitHub answered HTTP {code}")),
        (false, _) => Visibility::Unknown("could not reach api.github.com".into()),
    }
}

pub const RATE_LIMITED: &str = "GitHub's limit for requests without credentials (60 an hour from this address) is used up for now; it resets within the hour";

/// A 403 or 429 with no requests left is GitHub's rate limit, not a refusal.
pub fn rate_limited(http_code: &str, remaining: &str) -> bool {
    matches!(http_code.trim(), "403" | "429") && remaining.trim() == "0"
}

/// One GET without credentials: (curl ran, HTTP status, x-ratelimit-remaining, curl's stderr).
pub fn get(url: &str) -> (bool, String, String, String) {
    let o = sys::capture(
        "curl",
        &[
            "-sS",
            "-o",
            "/dev/null",
            "-m",
            "10",
            "-w",
            "%{http_code} %header{x-ratelimit-remaining}",
            url,
        ],
    );
    let mut w = o.stdout.split_whitespace();
    let code = w.next().unwrap_or_default().to_string();
    let remaining = w.next().unwrap_or_default().to_string();
    (o.ok, code, remaining, o.stderr.trim().to_string())
}

/// Asked once per repository in a run (doctor checks every runner, often several of one
/// repository, and GitHub allows 60 requests an hour without credentials).
pub fn of_repo(owner: &str, repo: &str) -> Visibility {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<String, Visibility>>> = OnceLock::new();
    let key = format!("{owner}/{repo}");
    let seen = SEEN.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = seen.lock().ok().and_then(|m| m.get(&key).cloned()) {
        return v;
    }
    if !sys::have("curl") {
        return Visibility::Unknown("curl is not installed".into());
    }
    let (ran, code, remaining, _) = get(&format!("https://api.github.com/repos/{key}"));
    let v = classify(ran, &code, &remaining);
    if let Ok(mut m) = seen.lock() {
        m.insert(key, v.clone());
    }
    v
}

/// `owner/repo` from a registration URL such as https://github.com/owner/repo; None for an
/// organization registration.
pub fn repo_of_url(url: &str) -> Option<(String, String)> {
    let rest = url
        .trim_end_matches('/')
        .strip_prefix("https://github.com/")?;
    let (owner, repo) = rest.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
        .then(|| (owner.to_string(), repo.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        assert_eq!(classify(true, "200", "59"), Visibility::Public);
        assert_eq!(classify(true, "404\n", "58"), Visibility::NotPublic);
        assert_eq!(
            classify(true, "403", "12"),
            Visibility::Unknown("GitHub answered HTTP 403".into())
        );
        assert_eq!(
            classify(true, "403", "0"),
            Visibility::Unknown(RATE_LIMITED.into())
        );
        assert_eq!(
            classify(true, "429", "0"),
            Visibility::Unknown(RATE_LIMITED.into())
        );
        assert!(matches!(classify(false, "000", ""), Visibility::Unknown(_)));
    }

    #[test]
    fn urls() {
        assert_eq!(
            repo_of_url("https://github.com/o/r"),
            Some(("o".into(), "r".into()))
        );
        assert_eq!(repo_of_url("https://github.com/org"), None);
        assert_eq!(repo_of_url("https://example.com/o/r"), None);
    }
}
