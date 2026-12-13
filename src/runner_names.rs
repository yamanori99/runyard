//! Names derived from what a runner is registered to (0.9): nothing is chosen by hand, and the
//! same target, number and host always give the same names (knowledge: host-architecture.md,
//! section 6). For runner n of `owner/repo` on host h:
//!
//! | use                  | form                                   |
//! |----------------------|----------------------------------------|
//! | shown to people      | `owner/repo #n`                        |
//! | name on GitHub       | `h-n` (unique within the repository)   |
//! | key, directory       | `owner.repo.n`                         |
//! | systemd unit         | `runyard-runner@<key>.service`         |
//! | slice                | `runyard-owner_repo[_hash].slice`      |
//! | Linux user           | `ry-<repo, shortened>-<hash>-n`        |
//!
//! An organization (later) is `owner.n`, `runyard-owner.slice` and `ry-<owner>-<hash>-n`: a key of
//! a repository always has three or more dot-separated parts (an owner has no dot), so the two
//! never meet.
//!
//! The hash is the first 6 hex digits of FNV-1a (64 bit) of the lower-case `owner/repo` (or
//! `owner`): not for security, only to keep names unique where they are shortened or lose
//! characters. GitHub's owner and repository names are case-insensitive, so lower case loses
//! nothing.

use crate::target::Target;

/// The prefix of runyard's runner users: short, because ps and btop show about 8 characters of a
/// user name, and distinct from gha- (runyard before 0.9, and other tools) and runner (GitHub's
/// hosted images).
pub const USER_PREFIX: &str = "ry-";
/// Linux user names are at most 32 characters.
pub const USER_MAX: usize = 32;
pub const UNIT_PREFIX: &str = "runyard-runner@";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerName {
    pub target: Target,
    /// 1, 2, ... on its host.
    pub n: u32,
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn hash6(s: &str) -> String {
    format!("{:016x}", fnv1a(&s.to_lowercase()))
        .chars()
        .take(6)
        .collect()
}

impl RunnerName {
    pub fn new(target: Target, n: u32) -> RunnerName {
        RunnerName { target, n }
    }

    /// `owner/repo` (or `owner`): the part the hash is taken of.
    fn path(&self) -> String {
        match &self.target {
            Target::Repo { owner, repo } => format!("{owner}/{repo}"),
            Target::Org { org } => org.clone(),
        }
    }

    pub fn display(&self) -> String {
        match &self.target {
            Target::Repo { owner, repo } => format!("{owner}/{repo} #{}", self.n),
            Target::Org { org } => format!("{org} (organization) #{}", self.n),
        }
    }

    pub fn github_name(&self, host: &str) -> String {
        format!("{host}-{}", self.n)
    }

    /// The key: directory name and unit instance. Unit names allow [A-Za-z0-9:_.\-], which holds
    /// every character of GitHub's owner and repository names.
    pub fn key(&self) -> String {
        match &self.target {
            Target::Repo { owner, repo } => format!("{owner}.{repo}.{}", self.n),
            Target::Org { org } => format!("{org}.{}", self.n),
        }
    }

    pub fn unit(&self) -> String {
        format!("{UNIT_PREFIX}{}.service", self.key())
    }

    /// One level below runyard.slice: systemd reads a dash in a slice name as a level, so every
    /// character but letters and digits becomes `_`; a hash keeps the name unique if that lost
    /// anything.
    pub fn slice(&self) -> String {
        let part = |s: &str| -> (String, bool) {
            let mut lossy = false;
            let t = s
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c
                    } else {
                        lossy = true;
                        '_'
                    }
                })
                .collect();
            (t, lossy)
        };
        match &self.target {
            Target::Repo { owner, repo } => {
                let (o, lo) = part(owner);
                let (r, lr) = part(repo);
                if lo || lr {
                    format!("runyard-{o}_{r}_{}.slice", hash6(&self.path()))
                } else {
                    format!("runyard-{o}_{r}.slice")
                }
            }
            Target::Org { org } => {
                let (o, lo) = part(org);
                if lo {
                    format!("runyard-{o}_{}.slice", hash6(org))
                } else {
                    format!("runyard-{o}.slice")
                }
            }
        }
    }

    /// `ry-<name>-<hash>-<n>`, at most 32 characters, lower case letters, digits and dashes.
    pub fn user(&self) -> String {
        let name = match &self.target {
            Target::Repo { repo, .. } => repo,
            Target::Org { org } => org,
        };
        let mut slug = String::new();
        for c in name.to_lowercase().chars() {
            let c = if c.is_ascii_alphanumeric() { c } else { '-' };
            if !(c == '-' && (slug.is_empty() || slug.ends_with('-'))) {
                slug.push(c);
            }
        }
        let tail = format!("-{}-{}", hash6(&self.path()), self.n);
        let room = USER_MAX.saturating_sub(USER_PREFIX.len() + tail.len());
        let mut slug: String = slug.chars().take(room).collect();
        while slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug.push('r');
        }
        format!("{USER_PREFIX}{slug}{tail}")
    }

    /// The runner name in a key made by `key`, if it is one.
    pub fn from_key(key: &str) -> Option<RunnerName> {
        let (rest, n) = key.rsplit_once('.')?;
        let n: u32 = n.parse().ok().filter(|n| *n > 0)?;
        let ok = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        let target = match rest.split_once('.') {
            Some((owner, repo)) if ok(owner) && !owner.contains('.') && ok(repo) => Target::Repo {
                owner: owner.into(),
                repo: repo.into(),
            },
            None if ok(rest) => Target::Org { org: rest.into() },
            _ => return None,
        };
        Some(RunnerName { target, n })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(o: &str, r: &str, n: u32) -> RunnerName {
        RunnerName::new(
            Target::Repo {
                owner: o.into(),
                repo: r.into(),
            },
            n,
        )
    }

    #[test]
    fn names_of_a_repository_runner() {
        let r = repo("example", "OceanFlowBRAnalysis-dev", 1);
        assert_eq!(r.display(), "example/OceanFlowBRAnalysis-dev #1");
        assert_eq!(r.github_name("node-alpha"), "node-alpha-1");
        assert_eq!(r.key(), "example.OceanFlowBRAnalysis-dev.1");
        assert_eq!(
            r.unit(),
            format!("{UNIT_PREFIX}example.OceanFlowBRAnalysis-dev.1.service")
        );
        let s = r.slice();
        assert!(
            s.starts_with("runyard-example_OceanFlowBRAnalysis_dev_") && s.ends_with(".slice"),
            "{s}"
        );
        assert!(
            !s.trim_start_matches("runyard-").contains('-'),
            "one level below runyard.slice: {s}"
        );
        let u = r.user();
        assert!(
            u.starts_with("ry-oceanflowbranalysis") && u.ends_with("-1") && u.len() <= 32,
            "{u}"
        );
    }

    #[test]
    fn a_slice_without_lost_characters_has_no_hash() {
        assert_eq!(
            repo("example", "WeatherModel", 2).slice(),
            "runyard-example_WeatherModel.slice"
        );
    }

    #[test]
    fn names_are_deterministic_and_case_insensitive_where_github_is() {
        let a = repo("Example", "Paper", 1);
        let b = repo("example", "paper", 1);
        assert_eq!(a.user(), b.user());
        assert_eq!(a.user(), repo("Example", "Paper", 1).user());
    }

    #[test]
    fn names_that_shorten_or_lose_characters_stay_distinct() {
        let long = "a-very-long-repository-name-for-the-model-analysis";
        let names = [
            repo("example", long, 1),
            repo("example", &format!("{long}-2"), 1),
            repo("other", long, 1),
            repo("example", "a.b", 1),
            repo("example", "a-b", 1),
            repo("example", "a_b", 1),
        ];
        for (i, a) in names.iter().enumerate() {
            assert!(a.user().len() <= USER_MAX, "{}", a.user());
            for b in names.iter().skip(i + 1) {
                assert_ne!(a.user(), b.user());
                assert_ne!(a.slice(), b.slice());
                assert_ne!(a.key(), b.key());
            }
        }
    }

    #[test]
    fn a_user_name_is_valid_for_useradd() {
        for r in [
            repo("example", "--x--", 12),
            repo("example", "1", 3),
            repo("e", "\u{65e5}\u{672c}", 1),
        ] {
            let u = r.user();
            assert!(u.len() <= 32);
            assert!(u.starts_with("ry-"));
            assert!(
                u.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{u}"
            );
            assert!(!u.contains("--"), "{u}");
        }
    }

    #[test]
    fn keys_of_repositories_and_organizations_do_not_meet() {
        let org = RunnerName::new(
            Target::Org {
                org: "example".into(),
            },
            1,
        );
        assert_eq!(org.key(), "example.1");
        assert_eq!(RunnerName::from_key("example.1"), Some(org.clone()));
        let r = repo("example", "Model.jl", 2);
        assert_eq!(r.key(), "example.Model.jl.2");
        assert_eq!(RunnerName::from_key(&r.key()), Some(r));
        assert_eq!(RunnerName::from_key("example.x.0"), None);
        assert_eq!(RunnerName::from_key("../x.1"), None);
    }
}
