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
pub fn classify(ran: bool, http_code: &str) -> Visibility {
    match (ran, http_code.trim()) {
        (true, "200") => Visibility::Public,
        (true, "404") => Visibility::NotPublic,
        (true, code) => Visibility::Unknown(format!("GitHub answered HTTP {code}")),
        (false, _) => Visibility::Unknown("could not reach api.github.com".into()),
    }
}

pub fn of_repo(owner: &str, repo: &str) -> Visibility {
    if !sys::have("curl") {
        return Visibility::Unknown("curl is not installed".into());
    }
    let url = format!("https://api.github.com/repos/{owner}/{repo}");
    let o = sys::capture(
        "curl",
        &[
            "-sS",
            "-o",
            "/dev/null",
            "-m",
            "10",
            "-w",
            "%{http_code}",
            &url,
        ],
    );
    classify(o.ok, &o.stdout)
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
        assert_eq!(classify(true, "200"), Visibility::Public);
        assert_eq!(classify(true, "404\n"), Visibility::NotPublic);
        assert!(matches!(classify(true, "403"), Visibility::Unknown(_)));
        assert!(matches!(classify(false, "000"), Visibility::Unknown(_)));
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
