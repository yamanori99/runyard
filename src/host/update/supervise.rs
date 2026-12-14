//! runyard-update: the update a host starts by itself (`follow`), watched by the version it
//! replaces. A new version that switches but does not work (its runyard-master does not come up,
//! or doctor finds faults the host did not have) cannot be trusted to undo itself, so the old
//! program does it: it runs the new program's bootstrap as its child, checks the host after the
//! switch, and if the check fails goes back to the previous release (drained, no job cut) and
//! records the version as bad, so that `follow` never installs it again.
//!
//! The old program runs from a copy of itself, /var/lib/runyard/update/runyard-update, so that
//! the name of the role shows in ps and the journal, and so that the switch (which replaces
//! /usr/local/bin/runyard) and the pruning of old releases cannot take it away while it runs.

use crate::host::{Paths, say};
use crate::sys;
use std::fs;
use std::path::{Path, PathBuf};

/// Where the copy of the old program runs from.
pub fn dir(p: &Paths) -> PathBuf {
    p.var_lib.join("update")
}

/// The name of the copy: the role's name.
pub const NAME: &str = "runyard-update";

/// Put a copy of this program where it runs from as the supervisor; its path.
pub fn install_self(p: &Paths) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let d = dir(p);
    crate::host::mkdir_mode(&d, 0o755).map_err(|e| format!("{}: {e}", d.display()))?;
    let to = d.join(NAME);
    let tmp = d.join(format!(".{NAME}.new"));
    fs::copy(&exe, &tmp)
        .map_err(|e| format!("cannot copy {} to {}: {e}", exe.display(), tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &to).map_err(|e| format!("cannot put {} in place: {e}", to.display()))?;
    Ok(to)
}

/// The FAIL lines of `doctor --plain`: "name  detail". None when the output is not doctor's.
pub fn failures(plain: &str) -> Option<Vec<String>> {
    if !plain.lines().any(|l| l.starts_with('[')) {
        return None;
    }
    Some(
        plain
            .lines()
            .filter_map(|l| l.strip_prefix("[FAIL"))
            .map(|l| l.trim_start_matches([' ', ']']).trim().to_string())
            .collect(),
    )
}

/// The check after the switch, from what was seen: Ok, or why the new version is bad.
pub fn verdict(
    roles: Result<(), &str>,
    says: &str,
    expected: &str,
    before: &[String],
    after: Option<&[String]>,
) -> Result<(), String> {
    if says.trim() != expected.trim() {
        return Err(format!(
            "the program in use says '{}', not '{}'",
            says.trim(),
            expected.trim()
        ));
    }
    if let Err(down) = roles {
        return Err(format!("{down} did not come up"));
    }
    let Some(after) = after else {
        return Err("doctor gave no answer".into());
    };
    if after.len() > before.len() {
        let new: Vec<&String> = after.iter().filter(|f| !before.contains(f)).collect();
        let shown = if new.is_empty() {
            after.iter().collect()
        } else {
            new
        };
        return Err(format!(
            "doctor finds {} failure(s), {} before the update: {}",
            after.len(),
            before.len(),
            shown
                .iter()
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    Ok(())
}

/// Versions found bad here (one token per line: vX.Y.Z or dev@<commit>).
pub fn bad(p: &Paths) -> Vec<String> {
    fs::read_to_string(p.var_lib.join("follow").join("bad"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(String::from)
        .collect()
}

fn mark_bad(p: &Paths, token: &str, why: &str) {
    let d = p.var_lib.join("follow");
    let _ = crate::host::mkdir_mode(&d, 0o755);
    super::steps::append(
        &d.join("bad"),
        &format!(
            "{token} {} {why}",
            crate::host::now_utc("%Y-%m-%dT%H:%M:%SZ")
        ),
    );
}

fn doctor_failures(program: &Path) -> Option<Vec<String>> {
    let o = sys::capture(
        &program.to_string_lossy(),
        &["doctor", "--plain", "--offline"],
    );
    failures(&o.stdout)
}

/// Are the resident roles active (runyard-master, and each other enabled role: runyard-observe,
/// runyard-scout), within `secs`? Err names the ones that are not.
fn roles_up(secs: u64) -> Result<(), String> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let down: Vec<&str> = ROLES
            .iter()
            .copied()
            .filter(|u| {
                (*u == "runyard-master.service"
                    || sys::capture("systemctl", &["is-enabled", u]).stdout.trim() == "enabled")
                    && !sys::capture("systemctl", &["is-active", "-q", u]).ok
            })
            .collect();
        if down.is_empty() {
            return Ok(());
        }
        if std::time::Instant::now() >= until || crate::host::interrupted().is_some() {
            return Err(down.join(", "));
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// The resident roles a host needs running after an update.
const ROLES: [&str; 3] = [
    "runyard-master.service",
    "runyard-observe.service",
    "runyard-scout.service",
];

/// How long the bootstrap options let the drain wait (`--drain-timeout N`; else an hour).
pub fn job_wait_of(args: &[String]) -> u64 {
    args.iter()
        .position(|a| a == "--drain-timeout")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600)
}

/// `runyard-update host supervise --new PROGRAM --token TOKEN [bootstrap options]`: the command
/// of runyard-update.service when the host updates itself.
pub fn main(new: &str, token: &str, args: &[String]) -> i32 {
    let job_wait = job_wait_of(args);
    crate::host::guard_signals();
    let p = Paths::get();
    if !crate::host::testing() && !sys::is_root() {
        crate::out::error("runyard: host supervise must run as root (sudo)");
        return 1;
    }
    let before_release = super::release::current(&p);
    // what doctor finds now, with the program in use: only faults the new version brings count
    let in_use = p.opt.join("current").join("bin").join("runyard");
    let before = doctor_failures(&in_use).unwrap_or_default();
    let expected = sys::capture(new, &["--version"]).stdout;
    say(&format!(
        "{NAME}: installing {token} ({}); this program ({}) checks the host after the switch and goes back if it does not work",
        expected.trim(),
        env!("RUNYARD_VERSION_LONG")
    ));
    let mut cmd = std::process::Command::new(new);
    cmd.args(["host", "bootstrap"]).args(args);
    let rc = match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            say(&format!("{NAME}: cannot run {new}: {e}"));
            super::channel::record(
                &p,
                "failed",
                &format!("{token}: cannot run its program: {e}; nothing was changed"),
            );
            return 1;
        }
    };
    if crate::host::interrupted().is_some() {
        // cancelled: the bootstrap started the runners again; nothing to judge
        return rc;
    }
    if rc != 0 {
        super::channel::record(
            &p,
            "failed",
            &format!(
                "{token}: the update ended with exit code {rc} (a job ran past the wait, or a step failed; log: {}); the next window tries again",
                p.update_out.display()
            ),
        );
        return rc;
    }
    if super::release::current(&p) == before_release {
        super::channel::record(&p, "ok", &format!("{token}: nothing was switched"));
        return 0;
    }
    say("");
    say(&format!("{NAME}: checking the host after the switch"));
    let says = sys::capture(&in_use.to_string_lossy(), &["--version"]).stdout;
    // the wrong program in use needs no further look
    let same = says.trim() == expected.trim();
    let roles = if same { roles_up(90) } else { Ok(()) };
    let up = same && roles.is_ok();
    // doctor right after a start can see a runner still starting: the better of three looks
    let mut after: Option<Vec<String>> = None;
    for i in 0..(if up { 3 } else { 0 }) {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_secs(20));
        }
        let f = doctor_failures(&in_use);
        if let Some(f) = f
            && after.as_ref().is_none_or(|a| f.len() < a.len())
        {
            after = Some(f);
        }
        if after.as_ref().is_some_and(|a| a.len() <= before.len()) {
            break;
        }
    }
    match verdict(
        roles.as_ref().map(|_| ()).map_err(String::as_str),
        &says,
        &expected,
        &before,
        after.as_deref(),
    ) {
        Ok(()) => {
            say(&format!("{NAME}: ✓ {token} works here"));
            super::channel::record(
                &p,
                "ok",
                &format!("installed {token}; checked after the switch"),
            );
            0
        }
        Err(why) => {
            say(&format!("{NAME}: ✗ {token} does not work here: {why}"));
            say(&format!(
                "{NAME}: going back to the previous release ({})",
                before_release.as_deref().unwrap_or("?")
            ));
            mark_bad(&p, token, &why);
            // drained as any rollback: the jobs that started meanwhile end first
            let back = super::bootstrap::rollback(job_wait.max(600));
            let detail = if back == 0 {
                format!(
                    "{token} was installed and taken back: {why}; it is never installed again here, and the next build is"
                )
            } else {
                format!(
                    "{token} was installed, does not work ({why}), and going back failed (exit {back}); see {} and run runyard doctor",
                    p.update_out.display()
                )
            };
            super::channel::record(&p, "rolled-back", &detail);
            // what `runyard sync --watch` and status read
            let _ = crate::host::write_atomic(
                &p.update_result,
                format!("1 {}\n", crate::host::now_utc("%Y-%m-%dT%H:%M:%SZ")).as_bytes(),
                0o644,
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_failures_are_read_from_its_plain_lines() {
        let out = "[OK     ] host          ok\n[FAIL   ] runyard-master  not running\n[WARN   ] clock  12 s off\n[FAIL   ] job network  192.0.2.1: NOT DENIED\n\nsummary: 1 ok\n";
        assert_eq!(
            failures(out),
            Some(vec![
                "runyard-master  not running".to_string(),
                "job network  192.0.2.1: NOT DENIED".to_string()
            ])
        );
        assert_eq!(failures("[OK     ] host ok\n"), Some(vec![]));
        assert_eq!(failures("bash: runyard: not found\n"), None);
    }

    #[test]
    fn the_wait_for_jobs_comes_from_the_bootstrap_options() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(job_wait_of(&a(&["--drain-timeout", "9000"])), 9000);
        assert_eq!(job_wait_of(&a(&["--verbose"])), 3600);
    }

    #[test]
    fn a_version_is_bad_when_the_host_is_worse_after_the_switch() {
        let v = "runyard 0.22.0 (abc1234)";
        let old = vec!["clock  off".to_string()];
        assert!(verdict(Ok(()), v, v, &old, Some(&old)).is_ok());
        assert!(verdict(Ok(()), v, v, &old, Some(&[])).is_ok());
        let e = verdict(
            Ok(()),
            v,
            v,
            &old,
            Some(&["clock  off".into(), "seats  stuck".into()]),
        )
        .unwrap_err();
        assert!(
            e.contains("2 failure(s), 1 before")
                && e.contains("seats stuck")
                && !e.contains("clock"),
            "{e}"
        );
        assert!(
            verdict(Err("runyard-observe.service"), v, v, &old, Some(&old))
                .unwrap_err()
                .contains("runyard-observe.service did not come up")
        );
        assert!(verdict(Ok(()), "runyard 0.21.0 (def5678)", v, &old, Some(&old)).is_err());
        assert!(
            verdict(Ok(()), v, v, &old, None)
                .unwrap_err()
                .contains("no answer")
        );
    }
}
