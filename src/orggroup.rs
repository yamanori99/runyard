//! The runner group of an organization served as a whole (sync, serve = ["<org>"]).
//!
//! Runners of an organization are registered into one runner group, `runyard`. Which
//! repositories may use them is the group's setting, kept by sync: only the selected repositories
//! (`visibility = selected`), never public ones (`allows_public_repositories = false`), and the
//! selection is the organization's private repositories that want these runners (discover.rs).
//! Every change to the group is an organization setting, so sync lists it first in its plan and
//! makes it only after `--apply` and the confirmation.

use crate::cli::discover::{Found, Gh};

/// The name of the runner group runyard keeps in an organization.
pub const GROUP: &str = "runyard";

/// The group as GitHub has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub id: u64,
    pub visibility: String,
    pub allows_public: bool,
    /// (full name, id) of the selected repositories.
    pub repos: Vec<(String, u64)>,
}

impl Group {
    /// Does the group keep public and unselected repositories out?
    pub fn safe(&self) -> bool {
        self.visibility == "selected" && !self.allows_public
    }
}

/// A change to the group, in the order they are made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Create {
        repos: Vec<(String, u64)>,
    },
    MakeSafe {
        visibility: String,
        allows_public: bool,
    },
    SetRepos {
        add: Vec<String>,
        remove: Vec<String>,
        ids: Vec<u64>,
    },
}

impl Change {
    pub fn describe(&self, org: &str) -> String {
        match self {
            Change::Create { repos } => format!(
                "create runner group {GROUP} in organization {org}: selected repositories only, no public repositories; {}",
                names(repos.iter().map(|(r, _)| r.as_str()))
            ),
            Change::MakeSafe {
                visibility,
                allows_public,
            } => format!(
                "runner group {GROUP} in organization {org}: selected repositories only and no public repositories (now: visibility {visibility}, public repositories {})",
                if *allows_public { "allowed" } else { "refused" }
            ),
            Change::SetRepos { add, remove, .. } => {
                let mut parts = vec![];
                if !add.is_empty() {
                    parts.push(format!("add {}", add.join(", ")));
                }
                if !remove.is_empty() {
                    parts.push(format!("remove {}", remove.join(", ")));
                }
                format!(
                    "runner group {GROUP} in organization {org}: {}",
                    parts.join("; ")
                )
            }
        }
    }
}

fn names<'a>(it: impl Iterator<Item = &'a str>) -> String {
    let v: Vec<&str> = it.collect();
    if v.is_empty() {
        "no repository yet".into()
    } else {
        format!("repositories {}", v.join(", "))
    }
}

fn json(text: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(text).map_err(|_| "GitHub's answer is not JSON".to_string())
}

/// Read the group, if the organization has one named GROUP.
pub fn read(gh: &dyn Gh, org: &str) -> Result<Option<Group>, String> {
    let t = gh
        .get(
            &format!("orgs/{org}/actions/runner-groups?per_page=100"),
            false,
        )?
        .ok_or_else(|| {
            format!("cannot read the runner groups of {org} (are you an owner of it?)")
        })?;
    let v = json(&t)?;
    let Some(g) = v
        .get("runner_groups")
        .and_then(|x| x.as_array())
        .and_then(|a| {
            a.iter()
                .find(|g| g.get("name").and_then(|x| x.as_str()) == Some(GROUP))
        })
    else {
        return Ok(None);
    };
    let id = g
        .get("id")
        .and_then(|x| x.as_u64())
        .ok_or("a runner group without an id")?;
    let visibility = g
        .get("visibility")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let allows_public = g
        .get("allows_public_repositories")
        .and_then(|x| x.as_bool())
        .unwrap_or(true);
    let mut repos = vec![];
    if visibility == "selected" {
        let t = gh
            .get(
                &format!("orgs/{org}/actions/runner-groups/{id}/repositories?per_page=100"),
                false,
            )?
            .ok_or("cannot read the repositories of the runner group")?;
        let v = json(&t)?;
        for r in v
            .get("repositories")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
        {
            if let (Some(f), Some(i)) = (
                r.get("full_name").and_then(|x| x.as_str()),
                r.get("id").and_then(|x| x.as_u64()),
            ) {
                repos.push((f.to_string(), i));
            }
        }
        repos.sort();
    }
    Ok(Some(Group {
        id,
        visibility,
        allows_public,
        repos,
    }))
}

/// What must change so that the group serves exactly `want`, and safely.
pub fn plan(current: Option<&Group>, want: &[Found]) -> Vec<Change> {
    let mut want: Vec<(String, u64)> = want.iter().map(|f| (f.full.clone(), f.id)).collect();
    want.sort();
    want.dedup();
    let Some(g) = current else {
        return vec![Change::Create { repos: want }];
    };
    let mut out = vec![];
    if !g.safe() {
        out.push(Change::MakeSafe {
            visibility: g.visibility.clone(),
            allows_public: g.allows_public,
        });
    }
    let low = |s: &str| s.to_ascii_lowercase();
    let add: Vec<String> = want
        .iter()
        .filter(|(r, _)| !g.repos.iter().any(|(x, _)| low(x) == low(r)))
        .map(|(r, _)| r.clone())
        .collect();
    let remove: Vec<String> = g
        .repos
        .iter()
        .filter(|(r, _)| !want.iter().any(|(x, _)| low(x) == low(r)))
        .map(|(r, _)| r.clone())
        .collect();
    if !g.safe() || !add.is_empty() || !remove.is_empty() {
        out.push(Change::SetRepos {
            add,
            remove,
            ids: want.iter().map(|(_, i)| *i).collect(),
        });
    }
    out
}

/// Make the changes. The group exists afterwards.
pub fn apply(gh: &dyn Gh, org: &str, changes: &[Change]) -> Result<(), String> {
    let mut id = read(gh, org)?.map(|g| g.id);
    for c in changes {
        match c {
            Change::Create { repos } => {
                let ids: Vec<u64> = repos.iter().map(|(_, i)| *i).collect();
                let t = gh.send(
                    "POST",
                    &format!("orgs/{org}/actions/runner-groups"),
                    &serde_json::json!({
                        "name": GROUP,
                        "visibility": "selected",
                        "selected_repository_ids": ids,
                        "allows_public_repositories": false,
                    }),
                )?;
                id = json(&t)?.get("id").and_then(|x| x.as_u64());
            }
            Change::MakeSafe { .. } => {
                let g = id.ok_or("the runner group is gone")?;
                gh.send(
                    "PATCH",
                    &format!("orgs/{org}/actions/runner-groups/{g}"),
                    &serde_json::json!({
                        "visibility": "selected",
                        "allows_public_repositories": false,
                    }),
                )?;
            }
            Change::SetRepos { ids, .. } => {
                let g = id.ok_or("the runner group is gone")?;
                gh.send(
                    "PUT",
                    &format!("orgs/{org}/actions/runner-groups/{g}/repositories"),
                    &serde_json::json!({ "selected_repository_ids": ids }),
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(full: &str, id: u64) -> Found {
        Found {
            full: full.into(),
            why: String::new(),
            id,
        }
    }

    fn group(vis: &str, public: bool, repos: &[(&str, u64)]) -> Group {
        Group {
            id: 9,
            visibility: vis.into(),
            allows_public: public,
            repos: repos.iter().map(|(r, i)| (r.to_string(), *i)).collect(),
        }
    }

    #[test]
    fn plans_the_group() {
        let want = [f("lab/b", 2), f("lab/a", 1)];
        assert_eq!(
            plan(None, &want),
            vec![Change::Create {
                repos: vec![("lab/a".into(), 1), ("lab/b".into(), 2)]
            }]
        );
        let same = group("selected", false, &[("lab/a", 1), ("lab/b", 2)]);
        assert!(plan(Some(&same), &want).is_empty());
        let more = group("selected", false, &[("lab/a", 1), ("lab/old", 3)]);
        assert_eq!(
            plan(Some(&more), &want),
            vec![Change::SetRepos {
                add: vec!["lab/b".into()],
                remove: vec!["lab/old".into()],
                ids: vec![1, 2]
            }]
        );
        // a group open to every repository (or public ones) is closed first
        let open = group("all", true, &[]);
        let p = plan(Some(&open), &want);
        assert!(matches!(p.first(), Some(Change::MakeSafe { .. })));
        assert!(matches!(p.get(1), Some(Change::SetRepos { ids, .. }) if ids == &vec![1, 2]));
        assert!(
            p[0].describe("lab")
                .contains("now: visibility all, public repositories allowed")
        );
        let unsafe_same = group("selected", true, &[("lab/a", 1), ("lab/b", 2)]);
        assert_eq!(plan(Some(&unsafe_same), &want).len(), 2);
    }

    #[test]
    fn reads_the_group() {
        use std::collections::BTreeMap;
        let mut m = BTreeMap::new();
        m.insert(
            "orgs/lab/actions/runner-groups?per_page=100".to_string(),
            r#"{"runner_groups":[{"id":1,"name":"Default","visibility":"all"},{"id":7,"name":"runyard","visibility":"selected","allows_public_repositories":false}]}"#.to_string(),
        );
        m.insert(
            "orgs/lab/actions/runner-groups/7/repositories?per_page=100".to_string(),
            r#"{"repositories":[{"id":2,"full_name":"lab/b"}]}"#.to_string(),
        );
        let g = read(&crate::cli::discover::tests::Fake(m), "lab").unwrap_or_default();
        assert_eq!(
            g,
            Some(group("selected", false, &[("lab/b", 2)])).map(|mut g| {
                g.id = 7;
                g
            })
        );
    }
}
