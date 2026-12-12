//! Finding the repositories that want lab runners, for `sync` (serve = ["<owner>"]).
//!
//! An owner named without a repository in the declaration is looked through on the
//! administrator's machine, with gh: every private, unarchived repository of the owner whose
//! workflows (default branch) ask for runners like these, or whose variable CI_RUNS_ON is set.
//! Public repositories are never looked at. Nothing here changes anything: sync shows what was
//! found in its plan and asks before it adds a runner.
//!
//! The administration rights that registration needs stay on this machine (gh). The hosts keep
//! read tokens only; they notice queued jobs of repositories with no runner and say so
//! (host/demand.rs), and the next sync here adds the runners.

use std::collections::BTreeSet;

/// GET requests to the GitHub REST API with the administrator's gh. Tests put a stand-in behind
/// this.
pub trait Gh {
    /// The answer's body; Ok(None) when GitHub answers 404. `raw` asks for a file's content.
    fn get(&self, path: &str, raw: bool) -> Result<Option<String>, String>;
    /// A change (POST, PUT, PATCH) with a JSON body; the answer's body.
    fn send(&self, method: &str, path: &str, body: &serde_json::Value) -> Result<String, String>;
}

/// gh on this machine.
pub struct GhCli;

impl Gh for GhCli {
    fn get(&self, path: &str, raw: bool) -> Result<Option<String>, String> {
        let mut args: Vec<&str> = vec!["api"];
        if raw {
            args.extend(["-H", "Accept: application/vnd.github.raw"]);
        }
        args.push(path);
        let o = std::process::Command::new("gh")
            .args(&args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("cannot run gh: {e}"))?;
        if o.status.success() {
            return Ok(Some(String::from_utf8_lossy(&o.stdout).into_owned()));
        }
        let err = String::from_utf8_lossy(&o.stderr);
        if err.contains("HTTP 404") || err.contains("Not Found") {
            return Ok(None);
        }
        Err(err.lines().next().unwrap_or("no output").trim().to_string())
    }

    fn send(&self, method: &str, path: &str, body: &serde_json::Value) -> Result<String, String> {
        use std::io::Write;
        let mut child = std::process::Command::new("gh")
            .args(["api", "-X", method, path, "--input", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run gh: {e}"))?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(body.to_string().as_bytes())
                .map_err(|e| format!("gh: {e}"))?;
        }
        let o = child.wait_with_output().map_err(|e| format!("gh: {e}"))?;
        if o.status.success() {
            Ok(String::from_utf8_lossy(&o.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&o.stderr)
                .lines()
                .next()
                .unwrap_or("no output")
                .trim()
                .to_string())
        }
    }
}

fn json(text: &str, what: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(text).map_err(|_| format!("GitHub's answer for {what} is not JSON"))
}

/// What kind of account an owner is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    /// The account gh is signed in as.
    Me,
    Organization,
    /// Another person's account: its private repositories cannot be listed.
    OtherUser,
}

pub fn owner_kind(gh: &dyn Gh, owner: &str) -> Result<OwnerKind, String> {
    let me = gh
        .get("user", false)?
        .ok_or("gh is not signed in (gh auth login)")?;
    let me = json(&me, "the signed-in user")?;
    if me
        .get("login")
        .and_then(|x| x.as_str())
        .is_some_and(|l| l.eq_ignore_ascii_case(owner))
    {
        return Ok(OwnerKind::Me);
    }
    let u = gh
        .get(&format!("users/{owner}"), false)?
        .ok_or_else(|| format!("there is no GitHub account '{owner}'"))?;
    match json(&u, owner)?.get("type").and_then(|x| x.as_str()) {
        Some("Organization") => Ok(OwnerKind::Organization),
        _ => Ok(OwnerKind::OtherUser),
    }
}

/// The labels of `runs-on` in a workflow, one list per job (as written; expressions kept whole).
/// A small reader for the forms workflows use: a scalar, a flow list `[a, b]` (also over several
/// lines), a block list, and `labels:` under a mapping (`group:` / `labels:`).
pub fn runs_on_lists(text: &str) -> Vec<Vec<String>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = vec![];
    let mut i = 0;
    while let Some(line) = lines.get(i).copied() {
        let indent = line.len() - line.trim_start().len();
        let t = line.trim_start().trim_start_matches("- ").trim_start();
        let Some(rest) = t.strip_prefix("runs-on:") else {
            i += 1;
            continue;
        };
        let (v, next) = value_at(&lines, i, rest, indent);
        out.push(v);
        i = next;
    }
    out
}

fn strip_comment(s: &str) -> &str {
    // a '#' that starts a comment follows a space (or starts the value); "${{" never has one
    if s.trim_start().starts_with('#') {
        return "";
    }
    s.split_once(" #").map_or(s, |(a, _)| a)
}

fn unquote(s: &str) -> String {
    s.trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .to_string()
}

fn flow_list(s: &str) -> Vec<String> {
    s.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(unquote)
        .filter(|x| !x.is_empty())
        .collect()
}

/// The value of a key whose text after the colon is `rest`, on line `i` indented by `indent`.
/// Returns the labels and the line to go on from.
fn value_at(lines: &[&str], i: usize, rest: &str, indent: usize) -> (Vec<String>, usize) {
    let v = strip_comment(rest).trim();
    if v.starts_with('[') {
        let mut acc = v.to_string();
        let mut j = i + 1;
        while !acc.contains(']')
            && let Some(l) = lines.get(j)
        {
            acc.push(' ');
            acc.push_str(strip_comment(l).trim());
            j += 1;
        }
        return (flow_list(&acc), j);
    }
    if !v.is_empty() && v != "|" && v != ">" {
        return (vec![unquote(v)], i + 1);
    }
    // a block below: a list of labels, or a mapping with labels:
    let mut labels = vec![];
    let mut j = i + 1;
    while let Some(l) = lines.get(j).copied() {
        let li = l.len() - l.trim_start().len();
        let t = strip_comment(l.trim_start()).trim();
        if t.is_empty() {
            j += 1;
            continue;
        }
        if li <= indent {
            break;
        }
        if let Some(x) = t.strip_prefix("- ") {
            labels.push(unquote(x));
            j += 1;
        } else if let Some(r) = t.strip_prefix("labels:") {
            let (v, n) = value_at(lines, j, r, li);
            labels.extend(v);
            j = n;
        } else {
            j += 1;
        }
    }
    (labels, j)
}

/// Does this workflow send a job to runners with `have` (lowercase)? It uses the variable
/// CI_RUNS_ON, or a job asks for self-hosted, for at least one of `ours` (the labels only these
/// runners carry, such as "lab"), and for nothing the runners lack.
pub fn wants(text: &str, have: &BTreeSet<String>, ours: &BTreeSet<String>) -> Option<String> {
    for labels in runs_on_lists(text) {
        if labels.iter().any(|l| l.contains("CI_RUNS_ON")) {
            return Some("runs-on uses the variable CI_RUNS_ON".into());
        }
        let low: Vec<String> = labels.iter().map(|l| l.to_ascii_lowercase()).collect();
        if low.iter().any(|l| l == "self-hosted")
            && low.iter().any(|l| ours.contains(l))
            && low.iter().all(|l| have.contains(l))
        {
            return Some(format!("runs-on: [{}]", labels.join(", ")));
        }
    }
    None
}

/// A repository found for an owner, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub full: String,
    pub why: String,
    /// GitHub's id of the repository (a runner group lists repositories by id).
    pub id: u64,
}

/// What looking through an owner gave.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub found: Vec<Found>,
    /// Private repositories looked at.
    pub looked: usize,
}

const PAGES: u32 = 10;

/// Look through the private repositories of the account gh is signed in as, or of an
/// organization.
pub fn look(
    gh: &dyn Gh,
    owner: &str,
    kind: OwnerKind,
    have: &BTreeSet<String>,
    ours: &BTreeSet<String>,
) -> Result<Look, String> {
    let mut repos: Vec<(String, u64)> = vec![];
    for page in 1..=PAGES {
        let path = match kind {
            OwnerKind::Organization => {
                format!("orgs/{owner}/repos?type=private&per_page=100&page={page}")
            }
            _ => {
                format!("user/repos?affiliation=owner&visibility=private&per_page=100&page={page}")
            }
        };
        let t = gh
            .get(&path, false)?
            .ok_or_else(|| format!("GitHub does not list the repositories of {owner}"))?;
        let v = json(&t, "the repository list")?;
        let list = v
            .as_array()
            .ok_or("GitHub's repository list is not a list")?;
        for r in list {
            let mine = r
                .pointer("/owner/login")
                .and_then(|x| x.as_str())
                .is_some_and(|l| l.eq_ignore_ascii_case(owner));
            let private = r.get("private").and_then(|x| x.as_bool()) == Some(true);
            let archived = r.get("archived").and_then(|x| x.as_bool()) == Some(true);
            let id = r.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
            if let Some(f) = r.get("full_name").and_then(|x| x.as_str())
                && mine
                && private
                && !archived
            {
                repos.push((f.to_string(), id));
            }
        }
        if list.len() < 100 {
            break;
        }
    }
    repos.sort();
    repos.dedup();
    let mut out = Look {
        looked: repos.len(),
        ..Look::default()
    };
    for (full, id) in repos {
        if gh
            .get(&format!("repos/{full}/actions/variables/CI_RUNS_ON"), false)?
            .is_some()
        {
            out.found.push(Found {
                full,
                why: "its variable CI_RUNS_ON is set".into(),
                id,
            });
            continue;
        }
        let Some(t) = gh.get(&format!("repos/{full}/contents/.github/workflows"), false)? else {
            continue;
        };
        let files = json(&t, &format!("{full}'s workflows"))?;
        let names: Vec<String> = files
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|f| f.get("type").and_then(|x| x.as_str()) == Some("file"))
                    .filter_map(|f| f.get("name").and_then(|x| x.as_str()))
                    .filter(|n| n.ends_with(".yml") || n.ends_with(".yaml"))
                    .filter(|n| {
                        n.chars()
                            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                    })
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        for n in names {
            let Some(text) = gh.get(
                &format!("repos/{full}/contents/.github/workflows/{n}"),
                true,
            )?
            else {
                continue;
            };
            if let Some(why) = wants(&text, have, ours) {
                out.found.push(Found {
                    full: full.clone(),
                    why: format!("{n}: {why}"),
                    id,
                });
                break;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_runs_on_forms() {
        let wf = r#"
jobs:
  a:
    runs-on: ubuntu-latest
  b:
    runs-on: [self-hosted, lab]   # here
  c:
    runs-on:
      - self-hosted
      - "Linux"
      - lab
  d:
    runs-on: ${{ fromJSON(vars.CI_RUNS_ON || '"ubuntu-latest"') }}
  e:
    runs-on:
      group: runyard
      labels: [self-hosted, lab]
  f:
    runs-on: [self-hosted,
      gpu]
"#;
        let l = runs_on_lists(wf);
        assert_eq!(l[0], vec!["ubuntu-latest"]);
        assert_eq!(l[1], vec!["self-hosted", "lab"]);
        assert_eq!(l[2], vec!["self-hosted", "Linux", "lab"]);
        assert!(l[3][0].contains("vars.CI_RUNS_ON"));
        assert_eq!(l[4], vec!["self-hosted", "lab"]);
        assert_eq!(l[5], vec!["self-hosted", "gpu"]);
        assert_eq!(l.len(), 6);
    }

    #[test]
    fn wants_only_jobs_these_runners_take() {
        let have = set(&["self-hosted", "linux", "x64", "lab"]);
        let ours = set(&["lab"]);
        let w = |s: &str| wants(s, &have, &ours);
        assert!(w("    runs-on: [self-hosted, lab]").is_some());
        assert!(w("    runs-on: [self-hosted, Linux, X64, lab]").is_some());
        assert!(w("    runs-on: ${{ fromJSON(vars.CI_RUNS_ON) }}").is_some());
        assert!(w("    runs-on: ubuntu-latest").is_none());
        // another self-hosted runner's job, or one asking for what these lack
        assert!(w("    runs-on: [self-hosted]").is_none());
        assert!(w("    runs-on: [self-hosted, lab, gpu]").is_none());
        assert!(w("    runs-on: [self-hosted, macOS, lab]").is_none());
    }

    pub struct Fake(pub BTreeMap<String, String>);
    impl Gh for Fake {
        fn get(&self, path: &str, _raw: bool) -> Result<Option<String>, String> {
            Ok(self.0.get(path).cloned())
        }
        fn send(&self, _m: &str, _p: &str, _b: &serde_json::Value) -> Result<String, String> {
            Err("read only".into())
        }
    }

    #[test]
    fn looks_through_private_repositories() {
        let mut m = BTreeMap::new();
        m.insert("user".into(), r#"{"login":"acme"}"#.into());
        m.insert("users/beta-lab".into(), r#"{"type":"Organization"}"#.into());
        m.insert("users/someone".into(), r#"{"type":"User"}"#.into());
        m.insert(
            "user/repos?affiliation=owner&visibility=private&per_page=100&page=1".into(),
            r#"[
              {"full_name":"acme/a","owner":{"login":"acme"},"private":true,"archived":false},
              {"full_name":"acme/b","owner":{"login":"acme"},"private":true,"archived":false},
              {"full_name":"acme/c","owner":{"login":"acme"},"private":true,"archived":false},
              {"full_name":"acme/old","owner":{"login":"acme"},"private":true,"archived":true},
              {"full_name":"acme/open","owner":{"login":"acme"},"private":false,"archived":false}
            ]"#
            .into(),
        );
        m.insert(
            "repos/acme/a/actions/variables/CI_RUNS_ON".into(),
            "{}".into(),
        );
        m.insert(
            "repos/acme/b/contents/.github/workflows".into(),
            r#"[{"type":"file","name":"ci.yml"},{"type":"file","name":"notes.md"}]"#.into(),
        );
        m.insert(
            "repos/acme/b/contents/.github/workflows/ci.yml".into(),
            "jobs:\n  t:\n    runs-on: [self-hosted, lab]\n".into(),
        );
        m.insert(
            "repos/acme/c/contents/.github/workflows".into(),
            r#"[{"type":"file","name":"ci.yml"}]"#.into(),
        );
        m.insert(
            "repos/acme/c/contents/.github/workflows/ci.yml".into(),
            "jobs:\n  t:\n    runs-on: ubuntu-latest\n".into(),
        );
        let gh = Fake(m);
        assert_eq!(owner_kind(&gh, "ACME"), Ok(OwnerKind::Me));
        assert_eq!(owner_kind(&gh, "beta-lab"), Ok(OwnerKind::Organization));
        assert_eq!(owner_kind(&gh, "someone"), Ok(OwnerKind::OtherUser));
        assert!(owner_kind(&gh, "nobody").is_err());
        let l = look(
            &gh,
            "acme",
            OwnerKind::Me,
            &set(&["self-hosted", "linux", "x64", "lab"]),
            &set(&["lab"]),
        )
        .unwrap_or_default();
        assert_eq!(l.looked, 3);
        let got: Vec<(&str, &str)> = l
            .found
            .iter()
            .map(|f| (f.full.as_str(), f.why.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("acme/a", "its variable CI_RUNS_ON is set"),
                ("acme/b", "ci.yml: runs-on: [self-hosted, lab]"),
            ]
        );
    }

    #[test]
    fn looks_through_an_organization() {
        let mut m = BTreeMap::new();
        m.insert(
            "orgs/beta-lab/repos?type=private&per_page=100&page=1".into(),
            r#"[{"id":41,"full_name":"beta-lab/model","owner":{"login":"beta-lab"},"private":true,"archived":false}]"#.into(),
        );
        m.insert(
            "repos/beta-lab/model/actions/variables/CI_RUNS_ON".into(),
            "{}".into(),
        );
        let l = look(
            &Fake(m),
            "beta-lab",
            OwnerKind::Organization,
            &set(&["self-hosted", "lab"]),
            &set(&["lab"]),
        )
        .unwrap_or_default();
        assert_eq!(l.found.len(), 1);
        assert_eq!(
            (l.found[0].full.as_str(), l.found[0].id),
            ("beta-lab/model", 41)
        );
    }
}
