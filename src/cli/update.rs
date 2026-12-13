//! `runyard update` on your own machine: install the latest release of runyard (or the one named),
//! or with --dev the development build of the default branch; with --all update every host of
//! the declaration file as well. Nothing is built here.

use crate::report::Report;
use std::path::PathBuf;
use std::process::Command;

/// The commit this binary was built from (empty if unknown; see build.rs).
pub const BUILT_FROM: &str = env!("RUNYARD_COMMIT");

fn short(c: &str) -> &str {
    c.get(..7).unwrap_or(c)
}

/// "✓ 0.22.0-DEV.10 (e574e50) checked (SHA-256, provenance)": the checks of a build in one line.
fn checked(rp: &mut Report, version: &str) {
    rp.ok(&format!(
        "{} checked ({})",
        crate::builds::version_name(version),
        if crate::builds::checks_provenance() {
            "SHA-256, provenance"
        } else {
            "SHA-256"
        }
    ));
}

fn this_host() -> String {
    Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this machine".into())
}

/// `runyard update --dev`: install the newest development build of the default branch (the pre-release
/// `dev-<commit>`, crate::dist) over this program, after the same checks as a release. Returns the exit
/// code and the program's path when it was replaced.
pub fn dev(verbose: bool) -> Result<(i32, Option<PathBuf>), String> {
    let mut rp = Report::stdout(verbose);
    rp.heading(&this_host(), Some("runyard update --dev"));
    let target = crate::builds::own_target().ok_or_else(|| {
        format!(
            "there is no development build for {} {}; build runyard yourself: cargo install --locked --path <your runyard checkout>",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let commit = crate::builds::dev_commit(target)?;
    let me = env!("RUNYARD_VERSION_LONG");
    if !crate::builds::is_release_build() && BUILT_FROM == commit {
        rp.ok(&format!(
            "runyard {me} is the development build published now (main at {})",
            short(&commit)
        ));
        return Ok((0, None));
    }
    let checks = std::cell::RefCell::new(Vec::<String>::new());
    let fetched = crate::builds::fetch_build(&crate::builds::Build::Dev(commit), target, &|s| {
        checks.borrow_mut().push(s.to_string())
    });
    for c in checks.take() {
        rp.detail(&c);
    }
    let mut f = fetched.map_err(|e| format!("{e}; nothing was installed"))?;
    crate::builds::check_runs(&mut f).map_err(|e| format!("{e}; nothing was installed"))?;
    checked(&mut rp, &f.version);
    let dest = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| format!("cannot tell where this runyard is: {e}"))?;
    crate::builds::install_over(&f.program, &dest)?;
    rp.ok(&format!(
        "installed at {} (was {}); back to the latest release: runyard update",
        crate::ui::tilde(&dest),
        crate::builds::version_name(me)
    ));
    Ok((0, Some(dest)))
}

/// Install a release of runyard (the latest, or `want`) over this program, after checking it
/// (crate::dist). Returns the exit code and the program's path when it was replaced.
pub fn release(want: Option<&str>, verbose: bool) -> Result<(i32, Option<PathBuf>), String> {
    let mut rp = Report::stdout(verbose);
    rp.heading(&this_host(), Some("runyard update"));
    let tag = match want {
        Some(t) => t.to_string(),
        None => crate::builds::latest_tag()?,
    };
    let me = env!("RUNYARD_VERSION_LONG");
    if crate::builds::is_release_build() && crate::builds::own_tag() == tag {
        rp.ok(&format!(
            "runyard {me} is release {tag}{}",
            if want.is_none() { ", the latest" } else { "" }
        ));
        return Ok((0, None));
    }
    let target = crate::builds::own_target().ok_or_else(|| {
        format!(
            "there is no release build for {} {}; build runyard yourself: cargo install --locked --path <your runyard checkout>",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let checks = std::cell::RefCell::new(Vec::<String>::new());
    let fetched = crate::builds::fetch(&tag, target, &|s| checks.borrow_mut().push(s.to_string()));
    for c in checks.take() {
        rp.detail(&c);
    }
    let mut f = fetched.map_err(|e| format!("{e}; nothing was installed"))?;
    crate::builds::check_runs(&mut f).map_err(|e| format!("{e}; nothing was installed"))?;
    checked(&mut rp, &f.version);
    let dest = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| format!("cannot tell where this runyard is: {e}"))?;
    crate::builds::install_over(&f.program, &dest)?;
    rp.ok(&format!(
        "installed at {} (was {})",
        crate::ui::tilde(&dest),
        crate::builds::version_name(me)
    ));
    Ok((0, Some(dest)))
}
