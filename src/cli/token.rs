//! `runyard token`: the read tokens with which the host asks GitHub which jobs are queued
//! (host/demand.rs). One fine-grained personal access token per owner (user or organization),
//! with read access to Actions and Metadata of the owner's repositories, nothing else.

use crate::host::master::demand::{self, Api};
use std::fs;
use std::path::Path;

pub const HOW: &str = "Create it at https://github.com/settings/personal-access-tokens/new: resource owner OWNER; repository access: All repositories (then the host also notices private repositories whose jobs wait for runners it does not have yet), or only the repositories this host serves; permissions: Actions: Read-only (Metadata: Read-only is added by itself), and for an organization served as a whole also the organization permission Self-hosted runners: Read-only; nothing else. Choose an expiry; runyard doctor warns when GitHub stops accepting it.";

fn require_root() -> Result<(), String> {
    if crate::host::testing() || crate::sys::is_root() {
        Ok(())
    } else {
        Err(
            "must run as root: sudo runyard token ... (or pass --host <name> from your machine)"
                .into(),
        )
    }
}

/// Ask for a token without echoing it.
pub fn prompt(owner: &str) -> Result<String, String> {
    crate::out::error(&format!("runyard: {}", HOW.replace("OWNER", owner)));
    let t = rpassword::prompt_password(format!("Paste the read token for {owner}: "))
        .map_err(|e| format!("cannot read the token from the terminal: {e}"))?;
    let t = t.trim().to_string();
    if demand::looks_like_pat(&t) {
        Ok(t)
    } else {
        Err("that does not look like a personal access token (github_pat_... or ghp_...)".into())
    }
}

/// Store the owner's token on this host and check it against the repositories it serves.
pub fn set(owner: &str, token_file: Option<&Path>) -> Result<i32, String> {
    if !demand::valid_owner(owner) {
        return Err(format!("not a GitHub user or organization name: {owner}"));
    }
    require_root()?;
    let token = match token_file {
        Some(f) => crate::registration_token::read_private_file(f, "token file")?
            .trim()
            .to_string(),
        None => prompt(owner)?,
    };
    if !demand::looks_like_pat(&token) {
        return Err("that does not look like a personal access token".into());
    }
    let dir = demand::tokens_dir();
    crate::host::mkdir_mode(&dir, 0o700)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    crate::host::write_atomic(&dir.join(owner), format!("{token}\n").as_bytes(), 0o600)
        .map_err(|e| format!("cannot write the token: {e}"))?;
    crate::host::say(&format!(
        "runyard: stored the read token for {owner} in {}/{owner} (root only)",
        dir.display()
    ));
    let bad = check(owner)?;
    reload_scout();
    crate::host::say("runyard: runyard-scout uses it from its next look (within a minute)");
    Ok(if bad { 1 } else { 0 })
}

/// Try the owner's token on each repository of the owner served here; true if any failed.
fn check(owner: &str) -> Result<bool, String> {
    let p = crate::host::Paths::get();
    let conf = crate::sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let served = demand::served(&p.records, &conf);
    let api = demand::Curl {
        dir: demand::tokens_dir(),
        until: None,
        memo: None,
    };
    let mut results: Vec<(String, Result<(), String>)> = vec![];
    let mut seen = std::collections::BTreeSet::new();
    for s in served
        .values()
        .filter(|s| s.owner.eq_ignore_ascii_case(owner))
    {
        if !seen.insert(s.repo.clone()) {
            continue;
        }
        // An organization's runners serve the repositories of its runner group: the token must
        // read the group; a repository's runners, its workflow runs.
        let (what, path) = if s.repo.is_empty() {
            (
                format!("{} (organization)", s.owner),
                format!("/orgs/{}/actions/runner-groups?per_page=1", s.owner),
            )
        } else {
            (
                format!("{}/{}", s.owner, s.repo),
                format!("/repos/{}/{}/actions/runs?per_page=1", s.owner, s.repo),
            )
        };
        results.push((
            what,
            api.get(owner, &path).map(|_| ()).map_err(|e| e.to_string()),
        ));
    }
    let any = !results.is_empty();
    let bad = results.iter().any(|(_, r)| r.is_err());
    let errors: std::collections::BTreeSet<&String> = results
        .iter()
        .filter_map(|(_, r)| r.as_ref().err())
        .collect();
    if results.len() > 1 && errors.len() == 1 && results.iter().all(|(_, r)| r.is_err()) {
        // the same answer for every repository: about the token, not the repositories
        if let Some(e) = errors.first() {
            let all: Vec<&str> = results.iter().map(|(w, _)| w.as_str()).collect();
            crate::host::say(&format!("  XX  {}: {e}", all.join(", ")));
        }
    } else {
        for (what, r) in &results {
            match r {
                Ok(()) if what.ends_with("(organization)") => crate::host::say(&format!(
                    "  ok  {what}: the token can read its runner groups"
                )),
                Ok(()) => crate::host::say(&format!(
                    "  ok  {what}: the token can read its workflow runs"
                )),
                Err(e) => crate::host::say(&format!("  XX  {what}: {e}")),
            }
        }
    }
    if !any {
        crate::host::say(&format!(
            "  no repository of {owner} has runners on this host yet; the token is kept for when one does"
        ));
    }
    Ok(bad)
}

/// runyard-scout gets the tokens as credentials when it starts (LoadCredential=): a restart hands
/// it the tokens as they are now. Not started if it is not running.
fn reload_scout() {
    if !crate::host::testing() {
        let _ = crate::sys::capture("systemctl", &["try-restart", "runyard-scout.service"]);
    }
}

pub fn remove(owner: &str) -> Result<i32, String> {
    if !demand::valid_owner(owner) {
        return Err(format!("not a GitHub user or organization name: {owner}"));
    }
    require_root()?;
    let f = demand::tokens_dir().join(owner);
    let _ = fs::remove_file(demand::expiry_dir().join(owner));
    match fs::remove_file(&f) {
        Ok(()) => {
            reload_scout();
            crate::host::say(&format!(
                "runyard: removed the read token for {owner}; seats go by turns for its repositories' runners"
            ));
            Ok(0)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::host::say(&format!("runyard: there is no read token for {owner}"));
            Ok(0)
        }
        Err(e) => Err(format!("cannot remove {}: {e}", f.display())),
    }
}

/// The owners with runners here, whether each has a token, and whether it works.
pub fn list() -> Result<i32, String> {
    require_root()?;
    let p = crate::host::Paths::get();
    let conf = crate::sys::Conf::parse(&fs::read_to_string(&p.conf).unwrap_or_default());
    let served = demand::served(&p.records, &conf);
    let mut owners: std::collections::BTreeSet<String> =
        served.values().map(|s| s.owner.clone()).collect();
    if let Ok(rd) = fs::read_dir(demand::tokens_dir()) {
        owners.extend(
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|o| demand::valid_owner(o)),
        );
    }
    if owners.is_empty() {
        crate::host::say("no runners and no read tokens on this host");
        return Ok(0);
    }
    let mut bad = false;
    for o in owners {
        match demand::read_token(&demand::tokens_dir(), &o) {
            Ok(_) => {
                crate::host::say(&format!("{o}: read token stored"));
                bad |= check(&o)?;
            }
            Err(e) => crate::host::say(&format!("{o}: {e}")),
        }
    }
    Ok(if bad { 1 } else { 0 })
}
