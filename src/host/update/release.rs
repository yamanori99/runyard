//! Releases: the program, the hook and timer entry points and the runner service drop-in are
//! installed as one set and switched in one atomic step, so a host never runs a mix of old and
//! new files, and the previous set stays available for a rollback.
//!
//!   /opt/runyard/releases/<id>/{bin,hooks,maintenance,systemd}   one complete set per update
//!   /opt/runyard/current -> releases/<id>                        switched with one rename(2)
//!   /opt/runyard/hooks -> current/hooks                          the paths runners and timers use
//!   /opt/runyard/maintenance -> current/maintenance
//!   /usr/local/bin/runyard                                       a copy of current/bin/runyard
//!
//! The runner calls its hooks by the path in its .env and needs a script there, and the timers of
//! older releases name scripts too, so hooks/ and maintenance/ hold one-line scripts that exec the
//! program of the release in use, so a rollback keeps every path the runners and timers use.

use crate::host::{Paths, embedded, manifest, mkdir_mode, write_atomic};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

/// The scripts in a release: (directory, file, the name in bin/ it runs, its arguments). The
/// runner calls its hooks by path and needs a .sh file there, and the units name the scripts, so
/// a rollback to an older release keeps every path valid.
pub const ENTRY_POINTS: &[(&str, &str, &str, &str)] = &[
    ("hooks", "job-started.sh", "runyard-clerk", "job-started"),
    (
        "hooks",
        "job-completed.sh",
        "runyard-clerk",
        "job-completed",
    ),
    (
        "maintenance",
        "runyard-cleanup.sh",
        "runyard",
        "host cleanup --when-due",
    ),
    ("maintenance", "runyard-clock.sh", "runyard", "host clock"),
    (
        "maintenance",
        "runyard-probe.sh",
        "runyard-probe",
        "--when-due",
    ),
    ("maintenance", "runyard-wreck.sh", "runyard-wreck", ""),
    (
        "maintenance",
        "runyard-os-update.sh",
        "runyard",
        "host os-update --scheduled",
    ),
    ("maintenance", "runyard-master.sh", "runyard-master", ""),
    ("maintenance", "runyard-scout.sh", "runyard-scout", ""),
    ("maintenance", "runyard-observe.sh", "runyard-observe", ""),
    (
        "maintenance",
        "runyard-runner-update.sh",
        "runyard",
        "host runner-update",
    ),
];

/// The names in bin/ besides runyard: links to it, so that the processes of each role carry
/// their own name in ps, top and the journal (crate::app::ROLES).
pub fn role_links() -> impl Iterator<Item = &'static str> {
    crate::app::ROLES.iter().map(|(name, _)| *name)
}

/// The script for an entry point: run `name` (runyard or one of its links) of the release in use.
pub fn entry_point(p: &Paths, name: &str, args: &str) -> String {
    let bin = p.opt.join("current/bin").join(name);
    let args = if args.is_empty() {
        String::new()
    } else {
        format!("{args} ")
    };
    format!(
        "#!/bin/sh\n# Installed by runyard: runs the program of the release in use.\nexec {} {args}\"$@\"\n",
        bin.display()
    )
}

/// Every link in `release`/bin points to runyard next to it. A link that names another file
/// would run another program under a name runyard's roles are trusted by.
pub fn check_links(release: &Path) -> Result<(), String> {
    for name in role_links() {
        let l = release.join("bin").join(name);
        // runyard-scout and runyard-observe came in 0.22: a release from before has neither the
        // link nor its unit's entry point
        if matches!(name, "runyard-scout" | "runyard-observe")
            && !release.join(format!("maintenance/{name}.sh")).exists()
            && fs::symlink_metadata(&l).is_err()
        {
            continue;
        }
        match fs::read_link(&l) {
            Ok(t) if t == Path::new("runyard") => {}
            Ok(t) => {
                return Err(format!(
                    "{} points to {}, not to runyard",
                    l.display(),
                    t.display()
                ));
            }
            Err(e) => return Err(format!("{} is not a link to runyard: {e}", l.display())),
        }
    }
    Ok(())
}

pub fn current(p: &Paths) -> Option<String> {
    let t = fs::read_link(p.opt.join("current")).ok()?;
    t.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// The release before `id` (default: the current one).
pub fn previous(p: &Paths, id: Option<&str>) -> Option<String> {
    let id = match id {
        Some(i) => i.to_string(),
        None => current(p)?,
    };
    let t = fs::read_to_string(p.opt.join("releases").join(id).join("previous")).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn copy_file(from: &Path, to: &Path, mode: u32) -> Result<(), String> {
    let data = fs::read(from).map_err(|e| format!("cannot read {}: {e}", from.display()))?;
    fs::write(to, data).map_err(|e| format!("cannot write {}: {e}", to.display()))?;
    fs::set_permissions(to, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
}

/// Build releases/<id> from `bin` (this program) and the embedded files, check it, and return
/// <id>. Nothing in use is touched; on failure nothing is left behind.
pub fn stage(p: &Paths, bin: &Path, commit: &str) -> Result<String, String> {
    let short: String = commit.chars().take(7).collect();
    let short = if short.is_empty() {
        "unknown".into()
    } else {
        short
    };
    let releases = p.opt.join("releases");
    let mut id = format!("{}-{short}", crate::host::now_utc("%Y%m%dT%H%M%SZ"));
    if releases.join(&id).exists() {
        id = format!("{id}-{}", std::process::id());
    }
    let stage = releases.join(format!(".staging-{id}"));
    let _ = fs::remove_dir_all(&stage);
    let r = (|| -> Result<(), String> {
        for d in ["bin", "hooks", "maintenance", "systemd"] {
            mkdir_mode(&stage.join(d), 0o755).map_err(|e| e.to_string())?;
        }
        mkdir_mode(&releases, 0o755).map_err(|e| e.to_string())?;
        mkdir_mode(&stage, 0o755).map_err(|e| e.to_string())?;
        copy_file(bin, &stage.join("bin/runyard"), 0o755)?;
        for name in role_links() {
            symlink("runyard", stage.join("bin").join(name)).map_err(|e| e.to_string())?;
        }
        check_links(&stage).map_err(|e| format!("{e}; nothing was changed"))?;
        for (dir, file, name, args) in ENTRY_POINTS {
            let f = stage.join(dir).join(file);
            fs::write(&f, entry_point(p, name, args)).map_err(|e| e.to_string())?;
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
        fs::write(
            stage.join("systemd").join(embedded::TEMPLATE_UNIT_NAME),
            embedded::TEMPLATE_UNIT,
        )
        .map_err(|e| e.to_string())?;
        fs::write(stage.join("commit"), format!("{commit}\n")).map_err(|e| e.to_string())?;
        crate::host::manifest::stage(&stage)?;
        // The staged program must run here (a truncated copy, a build for another machine).
        let v = Command::new(stage.join("bin/runyard"))
            .arg("--version")
            .output()
            .map_err(|e| format!("the staged runyard does not run: {e}; nothing was changed"))?;
        let answer = String::from_utf8_lossy(&v.stdout);
        if !v.status.success() || !answer.starts_with("runyard ") {
            return Err("the staged runyard does not answer --version; nothing was changed".into());
        }
        for (dir, file, _, _) in ENTRY_POINTS {
            let st = Command::new("sh")
                .arg("-n")
                .arg(stage.join(dir).join(file))
                .status()
                .map_err(|e| e.to_string())?;
            if !st.success() {
                return Err(format!("{file} does not parse; nothing was changed"));
            }
        }
        let _ = Command::new("sync").arg("-f").arg(&stage).status();
        fs::rename(&stage, releases.join(&id)).map_err(|e| e.to_string())
    })();
    if let Err(e) = r {
        let _ = fs::remove_dir_all(&stage);
        return Err(format!("release: {e}"));
    }
    Ok(id)
}

/// Point `current` at release `id` with one rename.
pub fn point(p: &Paths, id: &str) -> Result<(), String> {
    let tmp = p.opt.join(format!(".current.new.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    symlink(format!("releases/{id}"), &tmp).map_err(|e| e.to_string())?;
    fs::rename(&tmp, p.opt.join("current")).map_err(|e| e.to_string())
}

/// Replace the directory `name` (hooks or maintenance) left by older versions with a link into
/// `current`: one renameat2(RENAME_EXCHANGE) where the kernel allows it, else two renames.
fn link_dir(p: &Paths, name: &str) -> Result<(), String> {
    let path = p.opt.join(name);
    let want = format!("current/{name}");
    if fs::read_link(&path).is_ok_and(|t| t == Path::new(&want)) {
        return Ok(());
    }
    if fs::symlink_metadata(&path).is_err() {
        return symlink(&want, &path).map_err(|e| e.to_string());
    }
    let pid = std::process::id();
    let tmp = p.opt.join(format!(".{name}.link.{pid}"));
    let _ = fs::remove_file(&tmp);
    symlink(&want, &tmp).map_err(|e| e.to_string())?;
    if exchange(&tmp, &path) {
        let _ = fs::remove_dir_all(&tmp).or_else(|_| fs::remove_file(&tmp));
        return Ok(());
    }
    let old = p.opt.join(format!(".{name}.old.{pid}"));
    fs::rename(&path, &old).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&old).or_else(|_| fs::remove_file(&old));
    Ok(())
}

fn exchange(a: &Path, b: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(ca), Ok(cb)) = (
        CString::new(a.as_os_str().as_bytes()),
        CString::new(b.as_os_str().as_bytes()),
    ) else {
        return false;
    };
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (ca, cb);
        false
    }
    // The system call itself, not the C library's wrapper, which the musl of a static build lacks.
    // SAFETY: two valid NUL-terminated paths; renameat2 has no other preconditions.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            ca.as_ptr(),
            libc::AT_FDCWD,
            cb.as_ptr(),
            libc::RENAME_EXCHANGE,
        ) == 0
    }
}

/// Put the runner template of release `id` in place and write each runner's drop-ins again; the
/// number of runners.
pub fn apply_dropins(p: &Paths, id: &str) -> Result<usize, String> {
    // the template of this release, and each runner's slice
    let template = p
        .opt
        .join("releases")
        .join(id)
        .join("systemd")
        .join(embedded::TEMPLATE_UNIT_NAME);
    if let Ok(t) = fs::read(&template) {
        let _ = fs::create_dir_all(&p.systemd_dir);
        write_atomic(&p.systemd_dir.join(embedded::TEMPLATE_UNIT_NAME), &t, 0o644)
            .map_err(|e| e.to_string())?;
    }
    let units = template_units(p);
    for unit in &units {
        // how each runner starts is part of the release too (run --once since 0.21)
        crate::host::runner::instances::refresh_dropin(p, unit)?;
        crate::host::runner::slices::place(p, unit)?;
    }
    crate::host::runner::slices::prune(p);
    Ok(units.len())
}

/// The runners of the template (runyard-runner@<key>.service) that have a drop-in directory.
pub fn template_units(p: &Paths) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(&p.systemd_dir)
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    let u = n.strip_suffix(".d")?.to_string();
                    crate::instance::is_template_unit(&u).then_some(u)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// /usr/local/bin/runyard from the release in use.
pub fn install_cli(p: &Paths, id: &str) -> Result<bool, String> {
    let bin = p.opt.join("releases").join(id).join("bin/runyard");
    let Ok(data) = fs::read(&bin) else {
        return Ok(false);
    };
    if let Some(d) = p.usr_bin.parent() {
        let _ = fs::create_dir_all(d);
    }
    write_atomic(&p.usr_bin, &data, 0o755).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Make `id` current: program, hooks, maintenance entry points, units and drop-ins together.
/// What the release before placed and `id` does not is turned off and removed (manifest.rs); a
/// line for each. The caller runs daemon-reload.
pub fn switch(p: &Paths, id: &str) -> Result<Vec<String>, String> {
    if !p.opt.join("releases").join(id).join("hooks").is_dir() {
        return Err(format!("release: {id} does not exist"));
    }
    let dir = p.opt.join("releases").join(id);
    if dir.join("maintenance/runyard-master.sh").exists() {
        check_links(&dir).map_err(|e| format!("release: {e}"))?;
    }
    let before = current(p).filter(|b| b != id);
    if let Some(prev) = &before {
        fs::write(
            p.opt.join("releases").join(id).join("previous"),
            format!("{prev}\n"),
        )
        .map_err(|e| e.to_string())?;
    }
    manifest::install_units(p, id)?;
    point(p, id)?;
    link_dir(p, "hooks")?;
    link_dir(p, "maintenance")?;
    apply_dropins(p, id)?;
    install_cli(p, id)?;
    Ok(retire(p, before.as_deref(), id))
}

/// What release `from` placed and `to` does not, turned off and removed; a line for each.
/// Nothing when either has no manifest (a release from before manifests).
fn retire(p: &Paths, from: Option<&str>, to: &str) -> Vec<String> {
    match (
        from.and_then(|f| manifest::of_release(p, f)),
        manifest::of_release(p, to),
    ) {
        (Some(a), Some(b)) => manifest::retire(p, &a, &b),
        _ => vec![],
    }
}

/// Return to the release before the current one, with its units; its id, and a line for each
/// unit or file the release left had placed and that one has not (removed). The caller runs
/// daemon-reload.
pub fn rollback(p: &Paths) -> Result<(String, Vec<String>), String> {
    let cur = current(p).ok_or("release: no current release")?;
    let prev = previous(p, Some(&cur)).ok_or("release: no previous release")?;
    if !p.opt.join("releases").join(&prev).join("hooks").is_dir() {
        return Err(format!("release: previous release {prev} is gone"));
    }
    manifest::install_units(p, &prev)?;
    point(p, &prev)?;
    apply_dropins(p, &prev)?;
    install_cli(p, &prev)?;
    let said = retire(p, Some(&cur), &prev);
    Ok((prev, said))
}

/// Delete old releases; keep the newest `keep`, the current one and the one before it. What
/// only the deleted releases kept in runyard's directories goes with them (manifest.rs); a line
/// for each.
pub fn prune(p: &Paths) -> Vec<String> {
    let keep = crate::host::test_env("RUNYARD_RELEASES_KEEP")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3usize);
    let cur = current(p);
    let prev = previous(p, None);
    let Ok(rd) = fs::read_dir(p.opt.join("releases")) else {
        return vec![];
    };
    let mut all: Vec<(std::time::SystemTime, String, std::path::PathBuf)> = vec![];
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(".staging-") {
            let _ = fs::remove_dir_all(e.path());
            continue;
        }
        if let Ok(m) = e.metadata()
            && m.is_dir()
        {
            all.push((
                m.modified().unwrap_or(std::time::UNIX_EPOCH),
                name,
                e.path(),
            ));
        }
    }
    all.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut kept = vec![];
    let mut dropped = vec![];
    for (i, (_, name, path)) in all.iter().enumerate() {
        if i < keep || Some(name) == cur.as_ref() || Some(name) == prev.as_ref() {
            kept.push(manifest::of_release(p, name));
            continue;
        }
        // a release without a manifest leaves nothing known to collect
        if let Some(m) = manifest::of_release(p, name) {
            dropped.push(m);
        }
        let _ = fs::remove_dir_all(path);
    }
    let mut said = manifest::collect(p, &kept, &dropped);
    said.extend(manifest::remove_retired(p, &kept));
    said
}
