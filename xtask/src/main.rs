//! Development tasks of runyard, run with `cargo xtask <task>` (alias in .cargo/config.toml).
//!
//! - `export [--worktree] DIR`: write the package as it would be published into DIR: the
//!   committed tree (or, with --worktree, the files git tracks or would track, as they are now),
//!   without lab/ (the operator's own notes). A public repository is started from such a tree,
//!   without history.
//! - `check-public [--worktree | DIR | --text FILE]`: check the package before anything is published
//!   (docs/design.md, "No site in the package"):
//!   1. Gitleaks with .gitleaks.toml: secrets, private addresses, .local host names, e-mail
//!      addresses, home directories, Japanese text;
//!   2. the operator's own words (host names, repository and user names, ...) from a denylist
//!      kept outside the package, in file contents and in file names;
//!   3. no lab/ directory in the tree;
//!   4. the Rust rules: src/lib.rs denies unwrap, expect, panic, indexing that can panic,
//!      unreachable, todo and unimplemented, and clippy passes with -D warnings.
//!
//!   The denylist is the file $RUNYARD_DENYLIST (one term per line, # comments; a line
//!   `allow: PHRASE` names a phrase that may be published although it contains a term, such as
//!   the public repository's path; only that exact phrase is exempt), else
//!   lab/denylist.txt of this checkout, else denylist.txt of your runyard configuration
//!   (~/.config/runyard, $XDG_CONFIG_HOME honoured). Without one the check fails; RUNYARD_DENYLIST=none skips
//!   step 2 and says so. Findings are printed redacted, so that a CI log does not publish what it
//!   found. Gitleaks is $GITLEAKS, else `gitleaks` on PATH.
//!
//!   With `--text FILE`, only steps 1 and 2, on FILE: a pull request's title and body, which a
//!   squash merge copies into the commit message on main (lint.yml, job `pull request text`).
//! - `systemd-test [--keep]`: runyard against the real systemd 259 of Ubuntu 26.04 in a Docker
//!   container (systemd.rs).
//! - `skew-test [--from release|oldest|dev] [--keep]`: this checkout's runyard syncs a host that the latest
//!   release, the oldest release taken over and the newest development build (or one of them) set
//!   up (skew.rs).
//! - `release prepare`, `release next-dev [minor|patch]`, `release backport SHA`: the edits of a
//!   release pull request, of the one that follows it, and of a backport (release.rs).
//! - `sim [RUNS]`: the scheduler's policies side by side on simulated workloads (sim.rs).

mod netns;
mod release;
mod sim;
mod skew;
mod systemd;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

const DENIED_LINTS: &[&str] = &[
    "unwrap_used",
    "expect_used",
    "panic",
    "indexing_slicing",
    "unreachable",
    "todo",
    "unimplemented",
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["export", "--worktree", dir] => export(&root(), Mode::Worktree, Path::new(dir)).map(|()| 0),
        ["export", dir] => export(&root(), Mode::Commit, Path::new(dir)).map(|()| 0),
        ["check-public"] => check_public(Source::Export(Mode::Commit)),
        ["check-public", "--worktree"] => check_public(Source::Export(Mode::Worktree)),
        ["check-public", "--text", file] => check_public(Source::Text(PathBuf::from(file))),
        ["check-public", dir] => check_public(Source::Dir(PathBuf::from(dir))),
        ["systemd-test"] => systemd::run(&root(), false),
        ["systemd-test", "--keep"] => systemd::run(&root(), true),
        ["netns-test"] => netns::run(&root()),
        ["skew-test"] => skew::run(&root(), false, skew::From::All),
        ["skew-test", "--keep"] => skew::run(&root(), true, skew::From::All),
        ["skew-test", "--from", f] => skew::From::parse(f).and_then(|f| skew::run(&root(), false, f)),
        ["skew-test", "--from", f, "--keep"] => skew::From::parse(f).and_then(|f| skew::run(&root(), true, f)),
        ["release", "prepare"] => release::prepare(&root()),
        ["release", "next-dev"] => release::next_dev(&root(), release::Next::Minor),
        ["release", "next-dev", which] => release::Next::parse(which).and_then(|w| release::next_dev(&root(), w)),
        ["release", "backport", sha] => release::backport(&root(), sha),
        ["release", "backport", sha, dir] => release::backport(Path::new(dir), sha),
        ["sim"] => sim::run(20),
        ["sim", n] => n.parse().map_err(|_| format!("sim: not a number of runs: {n}")).and_then(sim::run),
        _ => Err("usage: cargo xtask export [--worktree] DIR\n       cargo xtask check-public [--worktree | DIR | --text FILE]\n       cargo xtask systemd-test [--keep]\n       cargo xtask netns-test (changes this machine's network)\n       cargo xtask skew-test [--from release|oldest|dev] [--keep]\n       cargo xtask release prepare\n       cargo xtask release next-dev [minor|patch]\n       cargo xtask release backport SHA [DIR]\n       cargo xtask sim [RUNS]".into()),
    };
    match r {
        Ok(0) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::from(2)
        }
    }
}

/// The checkout: the parent of this crate's directory.
fn root() -> PathBuf {
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    here.parent().map(Path::to_path_buf).unwrap_or(here)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Commit,
    Worktree,
}

enum Source {
    Export(Mode),
    Dir(PathBuf),
    /// The text of a pull request (its title and body), which a squash merge makes the commit
    /// message on main: steps 1 and 2 only.
    Text(PathBuf),
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

fn export(root: &Path, mode: Mode, out: &Path) -> Result<(), String> {
    if out.exists()
        && fs::read_dir(out)
            .map_err(|e| format!("cannot read {}: {e}", out.display()))?
            .next()
            .is_some()
    {
        return Err(format!("{} is not empty", out.display()));
    }
    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    match mode {
        Mode::Commit => {
            let tar = git(root, &["archive", "--format=tar", "HEAD"])?;
            let mut x = Command::new("tar")
                .arg("-x")
                .arg("-C")
                .arg(out)
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|e| format!("cannot run tar: {e}"))?;
            x.stdin
                .take()
                .ok_or("tar has no input")?
                .write_all(&tar)
                .map_err(|e| format!("cannot unpack the tree: {e}"))?;
            let st = x.wait().map_err(|e| e.to_string())?;
            if !st.success() {
                return Err("tar could not unpack the committed tree".into());
            }
        }
        Mode::Worktree => {
            let list = git(
                root,
                &[
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                ],
            )?;
            for name in list.split(|b| *b == 0).filter(|n| !n.is_empty()) {
                let rel = PathBuf::from(String::from_utf8_lossy(name).into_owned());
                let from = root.join(&rel);
                if !from.is_file() {
                    continue; // deleted but still in the index
                }
                let to = out.join(&rel);
                if let Some(d) = to.parent() {
                    fs::create_dir_all(d)
                        .map_err(|e| format!("cannot create {}: {e}", d.display()))?;
                }
                fs::copy(&from, &to).map_err(|e| format!("cannot copy {}: {e}", rel.display()))?;
            }
        }
    }
    let lab = out.join("lab");
    if lab.exists() {
        fs::remove_dir_all(&lab).map_err(|e| format!("cannot remove {}: {e}", lab.display()))?;
    }
    println!(
        "export: {} tree without lab/ in {}",
        if mode == Mode::Commit {
            "commit"
        } else {
            "worktree"
        },
        out.display()
    );
    Ok(())
}

struct Report {
    failed: bool,
}

impl Report {
    fn say(&self, s: &str) {
        println!("check-public: {s}");
    }
    fn bad(&mut self, s: &str) {
        println!("check-public: FAIL: {s}");
        self.failed = true;
    }
}

/// A scratch directory removed when dropped.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Result<Scratch, String> {
    let d = std::env::temp_dir().join(format!("runyard-xtask-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    Ok(Scratch(d))
}

/// The denylist: its terms, and the phrases that are allowed although they contain one.
#[derive(Debug, PartialEq)]
struct Denylist {
    terms: Vec<String>,
    allow: Vec<String>,
}

/// The denylist: Ok(None) when RUNYARD_DENYLIST=none.
fn denylist(root: &Path) -> Result<Option<Denylist>, String> {
    let file = match std::env::var("RUNYARD_DENYLIST") {
        Ok(v) if v == "none" => return Ok(None),
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => {
            let here = root.join("lab/denylist.txt");
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
                .map(|c| c.join("runyard/denylist.txt"));
            match config {
                Some(c) if !here.exists() && c.exists() => c,
                _ => here,
            }
        }
    };
    let text = fs::read_to_string(&file).map_err(|_| {
        "no denylist: put denylist.txt in ~/.config/runyard, or set RUNYARD_DENYLIST to a file of the terms that must not be published (or to none)".to_string()
    })?;
    Ok(Some(parse_denylist(&text)))
}

fn parse_denylist(text: &str) -> Denylist {
    let mut d = Denylist {
        terms: vec![],
        allow: vec![],
    };
    for l in text.lines().map(str::trim) {
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        match l.strip_prefix("allow:") {
            Some(a) if !a.trim().is_empty() => d.allow.push(a.trim().to_string()),
            Some(_) => {}
            None => d.terms.push(l.to_string()),
        }
    }
    d
}

/// Replace every allowed phrase in the files under `dir` (a scratch copy) with a neutral word,
/// so that the terms it contains are not reported there and still are everywhere else.
fn mask_allowed(dir: &Path, allow: &[String]) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(text) = fs::read_to_string(&p) {
                let masked = allow
                    .iter()
                    .fold(text.clone(), |t, a| t.replace(a.as_str(), "allowed-phrase"));
                if masked != text {
                    let _ = fs::write(&p, masked);
                }
            }
        }
    }
}

/// A term as a literal in a Gitleaks (Go RE2) regular expression.
fn regex_literal(term: &str) -> String {
    let mut s = String::new();
    for c in term.chars() {
        if "\\.+*?()|[]{}^$/".contains(c) {
            s.push('\\');
        }
        s.push(c);
    }
    s
}

fn denylist_rule(terms: &[String]) -> String {
    let alt: Vec<String> = terms.iter().map(|t| regex_literal(t)).collect();
    format!(
        "\n[[rules]]\nid = \"site-denylist\"\ndescription = \"A term of the operator's denylist (a site-specific value)\"\nregex = '''(?i)(?:{})'''\n",
        alt.join("|")
    )
}

/// Files under `dir` whose path (relative) contains a term, ignoring case.
fn names_with_terms(dir: &Path, terms: &[String]) -> Vec<PathBuf> {
    let lower: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
    let mut hits = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(dir) {
                let name = rel.to_string_lossy().to_lowercase();
                if lower.iter().any(|t| name.contains(t.as_str())) {
                    hits.push(rel.to_path_buf());
                }
            }
        }
    }
    hits
}

fn check_public(src: Source) -> Result<i32, String> {
    let root = root();
    let work = scratch()?;
    let mut r = Report { failed: false };
    let text_only = matches!(src, Source::Text(_));
    let tree = match src {
        Source::Export(mode) => {
            let t = work.0.join("tree");
            export(&root, mode, &t)?;
            t
        }
        Source::Dir(d) => {
            // a copy, so that allowed phrases can be masked without touching your files
            let t = work.0.join("tree");
            let ok = Command::new("cp")
                .arg("-a")
                .arg(&d)
                .arg(&t)
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                return Err(format!("cannot copy {}", d.display()));
            }
            t
        }
        Source::Text(f) => {
            let t = work.0.join("tree");
            fs::create_dir_all(&t).map_err(|e| format!("cannot create {}: {e}", t.display()))?;
            fs::copy(&f, t.join("pull-request.md"))
                .map_err(|e| format!("cannot read {}: {e}", f.display()))?;
            t
        }
    };
    let gitleaks = std::env::var("GITLEAKS").unwrap_or_else(|_| "gitleaks".into());
    if Command::new(&gitleaks)
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        r.bad("gitleaks is not installed (https://github.com/gitleaks/gitleaks; or set GITLEAKS=<path>)");
        return Ok(1);
    }

    // 2. the denylist becomes one more Gitleaks rule, and is checked against file names
    let mut config = fs::read_to_string(root.join(".gitleaks.toml"))
        .map_err(|e| format!("cannot read .gitleaks.toml: {e}"))?;
    match denylist(&root) {
        Ok(None) => r.say("WARNING: no denylist (RUNYARD_DENYLIST=none): the operator's own words were not checked"),
        Ok(Some(Denylist { terms, allow })) if !terms.is_empty() => {
            mask_allowed(&tree, &allow);
            if !allow.is_empty() {
                r.say(&format!("denylist: {} allowed phrase(s) exempt", allow.len()));
            }
            config.push_str(&denylist_rule(&terms));
            let names = names_with_terms(&tree, &terms);
            if !names.is_empty() {
                r.bad(&format!(
                    "{} file name(s) contain a denylisted term (names not shown)",
                    names.len()
                ));
            }
        }
        Ok(Some(_)) => {}
        Err(e) => {
            r.bad(&e);
            return Ok(1);
        }
    }
    let cfg = work.0.join("gitleaks.toml");
    fs::write(&cfg, config).map_err(|e| format!("cannot write {}: {e}", cfg.display()))?;

    // 1 and 2: contents
    let report = work.0.join("report.json");
    let o = Command::new(&gitleaks)
        .args([
            "dir",
            "--no-banner",
            "--redact=100",
            "--exit-code",
            "1",
            "-c",
        ])
        .arg(&cfg)
        .arg("--report-path")
        .arg(&report)
        .arg(&tree)
        .output()
        .map_err(|e| format!("cannot run gitleaks: {e}"))?;
    if o.status.success() {
        r.say("gitleaks: no findings");
    } else {
        r.bad("gitleaks found site-specific values or secrets (redacted):");
        match fs::read_to_string(&report)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        {
            Some(serde_json::Value::Array(findings)) => {
                let prefix = format!("{}/", tree.display());
                for f in findings {
                    let rule = f["RuleID"].as_str().unwrap_or("?");
                    let file = f["File"].as_str().unwrap_or("?").replace(&prefix, "");
                    let line = f["StartLine"].as_u64().unwrap_or(0);
                    println!("  {rule}: {file}:{line}");
                }
            }
            _ => print!("{}", String::from_utf8_lossy(&o.stdout)),
        }
    }

    if text_only {
        if r.failed {
            return Ok(1);
        }
        r.say("ok: nothing found in the text that must not be published");
        return Ok(0);
    }

    // 3. lab/ never goes out
    if tree.join("lab").exists() {
        r.bad("lab/ is in the tree");
    }

    // 4. Rust rules
    let lib = fs::read_to_string(tree.join("src/lib.rs")).unwrap_or_default();
    for lint in DENIED_LINTS {
        if !lib.contains(&format!("clippy::{lint}")) {
            r.bad(&format!("src/lib.rs does not deny clippy::{lint}"));
        }
    }
    let o = Command::new("cargo")
        .args([
            "clippy",
            "-q",
            "--locked",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ])
        .current_dir(&tree)
        .env("CARGO_TARGET_DIR", root.join("target/check-public"))
        .output();
    match o {
        Ok(o) if o.status.success() => r.say(
            "clippy: no warnings (the program cannot panic by unwrap, expect, panic or indexing)",
        ),
        Ok(o) => {
            r.bad("clippy:");
            for l in String::from_utf8_lossy(&o.stderr).lines().take(40) {
                println!("  {l}");
            }
        }
        Err(_) => r.say("WARNING: cargo is not installed; clippy was not run"),
    }

    if r.failed {
        return Ok(1);
    }
    r.say("ok: nothing found that must not be published");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denylist_skips_comments_and_blank_lines() {
        assert_eq!(
            parse_denylist("# names\nalpha\n\n  beta  \n#x\nallow: alpha/tool\nallow:\n"),
            Denylist {
                terms: vec!["alpha".to_string(), "beta".to_string()],
                allow: vec!["alpha/tool".to_string()],
            }
        );
    }

    #[test]
    fn only_the_allowed_phrase_is_masked() {
        let d = std::env::temp_dir().join(format!("runyard-xtask-mask-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        let f = d.join("a.md");
        let _ = fs::write(&f, "see alpha/tool and alpha alone\n");
        mask_allowed(&d, &["alpha/tool".into()]);
        assert_eq!(
            fs::read_to_string(&f).unwrap_or_default(),
            "see allowed-phrase and alpha alone\n"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn terms_become_literals_in_the_rule() {
        let rule = denylist_rule(&["a.b".into(), "c+d".into()]);
        assert!(rule.contains(r"(?i)(?:a\.b|c\+d)"), "{rule}");
        assert!(rule.contains("id = \"site-denylist\""));
    }

    #[test]
    fn file_names_are_matched_without_case() {
        let s = scratch().unwrap_or_else(|e| panic!("{e}"));
        let _ = fs::create_dir_all(s.0.join("docs"));
        let _ = fs::write(s.0.join("docs/Node-Alpha.md"), "x");
        let _ = fs::write(s.0.join("docs/other.md"), "x");
        let hits = names_with_terms(&s.0, &["node-alpha".into()]);
        assert_eq!(hits, vec![PathBuf::from("docs/Node-Alpha.md")]);
    }
}
