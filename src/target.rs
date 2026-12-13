//! Validation of repository targets and instance names.

/// What a runner is registered to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Repo { owner: String, repo: String },
    Org { org: String },
}

impl Target {
    /// Parse `owner/repo`, or `org` when `org` is true. A full https://github.com/ URL is accepted too.
    pub fn parse(s: &str, org: bool) -> Result<Target, String> {
        let s = s.trim().trim_end_matches('/');
        let s = s.strip_prefix("https://github.com/").unwrap_or(s);
        let s = s.strip_suffix(".git").unwrap_or(s);
        let parts: Vec<&str> = s.split('/').collect();
        let ok = |p: &str| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        // GitHub's user and organization names have no dot; runner keys rely on it
        let owner_ok = |p: &str| ok(p) && !p.contains('.') && !p.starts_with('-');
        match (org, parts.as_slice()) {
            (false, [o, r]) if owner_ok(o) && ok(r) && *r != "." && *r != ".." => {
                Ok(Target::Repo {
                    owner: o.to_string(),
                    repo: r.to_string(),
                })
            }
            (true, [o]) if owner_ok(o) => Ok(Target::Org { org: o.to_string() }),
            (false, _) => Err(format!(
                "expected <owner>/<repo>, got '{s}' (use --org for an organization)"
            )),
            (true, _) => Err(format!(
                "expected an organization name with --org, got '{s}'"
            )),
        }
    }

    pub fn url(&self) -> String {
        match self {
            Target::Repo { owner, repo } => format!("https://github.com/{owner}/{repo}"),
            Target::Org { org } => format!("https://github.com/{org}"),
        }
    }

    /// REST path prefix for runner endpoints.
    pub fn api_base(&self) -> String {
        match self {
            Target::Repo { owner, repo } => format!("repos/{owner}/{repo}/actions/runners"),
            Target::Org { org } => format!("orgs/{org}/actions/runners"),
        }
    }

    /// The target as `runyard add` takes it.
    pub fn arg(&self) -> String {
        match self {
            Target::Repo { owner, repo } => format!("{owner}/{repo}"),
            Target::Org { org } => format!("--org {org}"),
        }
    }

    pub fn display(&self) -> String {
        match self {
            Target::Repo { owner, repo } => format!("{owner}/{repo}"),
            Target::Org { org } => format!("{org} (organization)"),
        }
    }

    /// Parse a URL stored by the runner (`gitHubUrl` in `.runner`).
    pub fn from_url(url: &str) -> Option<Target> {
        let rest = url
            .trim_end_matches('/')
            .strip_prefix("https://github.com/")?;
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            [o, r] => Some(Target::Repo {
                owner: o.to_string(),
                repo: r.to_string(),
            }),
            [o] => Some(Target::Org { org: o.to_string() }),
            _ => None,
        }
    }
}

/// An instance name: a runner key (`owner.repo.n`; see runner_names.rs).
pub fn valid_instance(s: &str) -> bool {
    valid_key(s)
}

/// A runner key made from the target and number (owner.repo.n or org.n), and nothing else.
pub fn valid_key(s: &str) -> bool {
    s.len() <= 160 && crate::runner_names::RunnerName::from_key(s).is_some_and(|r| r.key() == s)
}

/// The base of the runner keys of a target: `owner.repo` (keys are `owner.repo.1`, ...), or
/// `org` for an organization.
pub fn key_base(t: &Target) -> String {
    match t {
        Target::Repo { owner, repo } => format!("{owner}.{repo}"),
        Target::Org { org } => org.clone(),
    }
}

/// "<base>.<n>" -> n, for the runner keys of the group <base>.
pub fn member_number(base: &str, name: &str) -> Option<u32> {
    let n = name.strip_prefix(base)?.strip_prefix('.')?;
    n.parse().ok().filter(|n| *n >= 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        assert_eq!(
            Target::parse("example/WeatherModel.jl", false).unwrap(),
            Target::Repo {
                owner: "example".into(),
                repo: "WeatherModel.jl".into()
            }
        );
        assert_eq!(
            Target::parse("https://github.com/a/b.git", false)
                .unwrap()
                .url(),
            "https://github.com/a/b"
        );
        assert_eq!(
            Target::parse("lab", true).unwrap().url(),
            "https://github.com/lab"
        );
        assert!(Target::parse("a", false).is_err());
        assert!(Target::parse("a/b/c", false).is_err());
        assert!(Target::parse("a/b", true).is_err());
        assert!(Target::parse("a/b c", false).is_err());
        assert!(Target::parse("a/$(x)", false).is_err());
    }

    #[test]
    fn round_trips_urls() {
        let t = Target::parse("o/r", false).unwrap();
        assert_eq!(Target::from_url(&t.url()), Some(t));
        assert_eq!(Target::from_url("https://example.com/o/r"), None);
    }

    #[test]
    fn instance_names() {
        // names of runyard before 0.10 are not instances any more
        assert!(!valid_instance("paper"));
        assert!(!valid_instance("old-br"));
        assert!(valid_instance("example.WeatherModel.jl.2"));
        assert!(valid_key("example.WeatherModel.jl.2"));
        assert!(!valid_key("example.x"));
        assert!(!valid_key("../x.1"));
        assert_eq!(
            member_number("example.WeatherModel.jl", "example.WeatherModel.jl.2"),
            Some(2)
        );
        assert_eq!(
            member_number("example.WeatherModel", "example.WeatherModel.jl.2"),
            None
        );
        assert_eq!(member_number("lab", "lab.1"), Some(1));
        assert_eq!(member_number("lab", "lab-1"), None);
        assert_eq!(
            key_base(&Target::parse("example/paper", false).unwrap()),
            "example.paper"
        );
        assert!(Target::parse("ex.ample/paper", false).is_err());
        assert_eq!(member_number("paper", "paper"), None);
        assert_eq!(member_number("paper", "paper-x"), None);
    }
}
