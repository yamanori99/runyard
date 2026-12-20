//! Runner instances on the host, below `runyard add` and `remove`: the instance user, the
//! runner's registration (run as that user), and its systemd unit, which root writes from its own
//! template without running anything from the runner's directory. That directory belongs to the
//! instance user, so any job can change what is in it (svc.sh, the unit template, .service); root
//! neither executes those files nor takes a unit name from them unchecked.
//!
//!   /etc/runyard/instances/<inst>.unit         root-owned record of the unit name
//!   /etc/systemd/system/<unit>.d/instance.conf  its drop-in (runyard-runner@.service)

use crate::host::{Paths, SAFE_PATH, embedded, mkdir_mode, runner::listener, write_atomic};
use crate::instance::{unit_in, valid_unit};
use crate::sys;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn runner_root(p: &Paths) -> Result<PathBuf, String> {
    let text = fs::read_to_string(&p.conf).map_err(|e| {
        format!(
            "cannot read {}: {e} (run the bootstrap first)",
            p.conf.display()
        )
    })?;
    Ok(PathBuf::from(sys::Conf::parse(&text).runner_root()))
}

/// The unit of `inst`, or None if it has none (see crate::instance::unit_in).
pub fn unit(p: &Paths, root: &Path, inst: &str) -> Option<String> {
    unit_in(
        &p.records,
        &p.systemd_dir,
        inst,
        &root.join(inst).join("actions-runner"),
    )
}

pub fn record(p: &Paths, inst: &str, unit: &str) -> Result<(), String> {
    mkdir_mode(&p.records, 0o755).map_err(|e| e.to_string())?;
    write_atomic(
        &p.records.join(format!("{inst}.unit")),
        format!("{unit}\n").as_bytes(),
        0o644,
    )
    .map_err(|e| e.to_string())
}

/// The unit file `name` of the release in use, or the copy built into this program (the same
/// text, from the same build), which is said.
fn release_file(p: &Paths, name: &str, built_in: &str) -> String {
    let f = p.opt.join("current/systemd").join(name);
    fs::read_to_string(&f).unwrap_or_else(|e| {
        // on stderr: `host unit install` prints the unit's name on stdout, for its caller
        crate::out::error(&format!(
            "runyard: cannot read {} ({e}); using the copy built into this program",
            f.display()
        ));
        built_in.into()
    })
}

/// The drop-in of a template runner: what differs per runner (user, directory, how it starts),
/// written by root from the instance name, never from the runner's directory. systemd starts
/// the listener directly (listener.rs).
pub fn instance_dropin(inst: &str, runner_dir: &Path) -> String {
    let (unit_extra, service) = (
        listener::DIRECT_UNIT_LINES,
        listener::direct_service_lines(runner_dir),
    );
    format!(
        "# runyard: {} (written by root; see runyard-runner@.service)\n[Unit]\nDescription=GitHub Actions runner for {} (runyard)\n{unit_extra}\n[Service]\nUser={}\nWorkingDirectory={}\n{service}",
        crate::instance::display_of(inst),
        crate::instance::display_of(inst),
        crate::instance::user_of(inst),
        runner_dir.display(),
    )
}

/// Write the drop-in of an installed template runner again from its record, as this release
/// writes it (an update changes how runners start). A unit without the drop-in is left alone.
pub fn refresh_dropin(p: &Paths, unit: &str) -> Result<(), String> {
    let Some(inst) = unit
        .strip_prefix(crate::runner_names::UNIT_PREFIX)
        .and_then(|r| r.strip_suffix(".service"))
        .filter(|k| crate::target::valid_key(k))
    else {
        return Ok(());
    };
    let f = p
        .systemd_dir
        .join(format!("{unit}.d"))
        .join("instance.conf");
    if !f.is_file() {
        return Ok(());
    }
    let rd = runner_root(p)?.join(inst).join("actions-runner");
    let text = instance_dropin(inst, &rd);
    if fs::read_to_string(&f).ok().as_deref() != Some(text.as_str()) {
        write_atomic(&f, text.as_bytes(), 0o644)
            .map_err(|e| format!("cannot write {}: {e}", f.display()))?;
    }
    Ok(())
}

/// Write the unit file (if missing) and the record; the unit name.
pub fn install_unit(p: &Paths, root: &Path, inst: &str) -> Result<String, String> {
    let rd = root.join(inst).join("actions-runner");
    let u = unit(p, root, inst).unwrap_or_else(|| crate::instance::unit_for(inst));
    if !valid_unit(&u) {
        return Err(format!("invalid unit name {u}"));
    }
    {
        let t = p.systemd_dir.join(embedded::TEMPLATE_UNIT_NAME);
        if !t.exists() {
            let text = release_file(p, embedded::TEMPLATE_UNIT_NAME, embedded::TEMPLATE_UNIT);
            write_atomic(&t, text.as_bytes(), 0o644)
                .map_err(|e| format!("cannot write {}: {e}", t.display()))?;
        }
        let d = p.systemd_dir.join(format!("{u}.d"));
        mkdir_mode(&d, 0o755).map_err(|e| e.to_string())?;
        write_atomic(
            &d.join("instance.conf"),
            instance_dropin(inst, &rd).as_bytes(),
            0o644,
        )
        .map_err(|e| e.to_string())?;
    }
    record(p, inst, &u)?;
    Ok(u)
}

/// Stop, disable and delete the unit and its drop-ins. Nothing if none is known.
pub fn uninstall_unit(p: &Paths, root: &Path, inst: &str, out: &mut dyn crate::host::Out) {
    let rec = p.records.join(format!("{inst}.unit"));
    let Some(u) = unit(p, root, inst) else {
        out.line(&format!("no service installed for {inst}"));
        let _ = fs::remove_file(rec);
        // the unit was removed before (remove --unregister-later does that first): what the
        // seats keep about it goes all the same
        for d in [
            crate::host::master::seats::dir(),
            crate::host::master::job_files::dir(),
        ] {
            crate::host::master::seats::forget(&d, &crate::instance::unit_for(inst));
        }
        return;
    };
    out.line(&format!("stopping and removing {u}"));
    let _ = sys::capture("systemctl", &["disable", "--now", &u]);
    let _ = fs::remove_dir_all(p.systemd_dir.join(format!("{u}.d")));
    let _ = fs::remove_file(rec);
    // the slice of its repository, once no runner is in it
    super::slices::prune(p);
    let _ = sys::capture("systemctl", &["daemon-reload"]);
    // a unit that ended in "failed" stays listed (not-found failed) until this
    let _ = sys::capture("systemctl", &["reset-failed", &u]);
    // what the seats keep about it: a standby left behind was given the free seat again and
    // again, for a unit that can no longer start (seen 2026-12-18)
    crate::host::master::seats::forget(&crate::host::master::seats::dir(), &u);
    crate::host::master::seats::forget(&crate::host::master::job_files::dir(), &u);
}

/// Install the unit of a registered runner with the drop-in of the release in use, and start it.
pub fn enable_service(p: &Paths, inst: &str) -> Result<String, String> {
    let root = runner_root(p)?;
    let rd = root.join(inst).join("actions-runner");
    if !rd.join(".runner").is_file() {
        return Err(format!("{} is not registered", rd.display()));
    }
    let u = install_unit(p, &root, inst)?;
    super::slices::place(p, &u)?;
    let o = sys::capture("systemctl", &["daemon-reload"]);
    if !o.ok {
        return Err(format!(
            "systemctl daemon-reload failed: {}",
            o.stderr.trim()
        ));
    }
    Ok(u)
}

/// Create the instance user and its directories (no sudo for it).
pub fn add_instance(p: &Paths, inst: &str) -> Result<PathBuf, String> {
    let root = runner_root(p)?;
    let user = crate::instance::user_of(inst);
    let home = root.join(inst);
    if crate::host::clerk::hooks::passwd_home(&user).is_some() {
        crate::host::say(&format!(
            "runyard: user {user} already exists; checking its directories"
        ));
    } else {
        let st = Command::new("useradd")
            .args(["--create-home", "--home-dir"])
            .arg(&home)
            .args(["--shell", "/bin/bash", "--user-group", &user])
            .status()
            .map_err(|e| format!("cannot run useradd: {e}"))?;
        if !st.success() {
            return Err(format!("useradd {user} failed ({st})"));
        }
    }
    for d in [home.clone(), home.join("actions-runner"), home.join("work")] {
        mkdir_mode(&d, 0o750).map_err(|e| e.to_string())?;
        let st = Command::new("chown")
            .arg(format!("{user}:{user}"))
            .arg(&d)
            .status()
            .map_err(|e| e.to_string())?;
        if !st.success() {
            return Err(format!("chown {} failed", d.display()));
        }
    }
    crate::host::say(&format!(
        "runyard: instance {inst}: user {user}, home {}",
        home.display()
    ));
    Ok(home)
}

/// The labels every runner of this host gets (besides self-hosted, Linux, X64): the setting
/// RUNYARD_LABELS (config key labels), "runyard" without it.
pub fn base_labels(conf: &crate::sys::Conf) -> String {
    conf.values
        .get("RUNYARD_LABELS")
        .filter(|l| {
            !l.is_empty()
                && l.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.,-".contains(c))
        })
        .cloned()
        .unwrap_or_else(|| "runyard".to_string())
}

/// As the instance user (gha-<inst>): unpack the runner and register it. The token comes from
/// RUNNER_REG_TOKEN or a prompt and reaches config.sh through ACTIONS_RUNNER_INPUT_TOKEN, never
/// as an argument (it would show in the process list).
/// With `direct` (version and SHA-256 from root), the runner is registered with
/// --disableupdate and unpacked from that version: runyard keeps its version (listener.rs).
pub fn install_runner(
    url: &str,
    labels: Option<&str>,
    name: Option<&str>,
    direct: Option<(&str, &str)>,
) -> Result<i32, String> {
    let me = crate::host::clerk::hooks::user_name().ok_or("cannot determine the current user")?;
    let inst = crate::instance::instance_of_user(&me)
        .ok_or_else(|| format!("must run as a runner user of runyard (current: {me})"))?;
    if crate::target::Target::from_url(url).is_none() {
        return Err(format!(
            "--url must look like https://github.com/<owner>[/<repo>] (got: '{url}')"
        ));
    }
    if let Some(l) = labels
        && !l
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.,-".contains(c))
    {
        return Err("--labels must be comma-separated [A-Za-z0-9_.-] labels".into());
    }
    let home = crate::host::clerk::hooks::passwd_home(&me).ok_or("no home directory in passwd")?;
    let rd = home.join("actions-runner");
    let wd = home.join("work");
    if !rd.is_dir() || !wd.is_dir() {
        return Err(format!("{} or {} missing", rd.display(), wd.display()));
    }
    if rd.join(".runner").exists() {
        return Err(format!(
            "{} is already registered; remove the registration first",
            rd.display()
        ));
    }
    let (version, sha) = match direct {
        Some((v, s)) => {
            let v = listener::Version::parse(v).ok_or("--version must look like 2.339.0")?;
            (v.to_string(), s.to_string())
        }
        None => embedded::runner_lock()?,
    };
    let tarball = format!("/opt/runyard/dist/actions-runner-linux-x64-{version}.tar.gz");
    verify_sha256(Path::new(&tarball), &sha)?;
    crate::host::say(&format!("runyard: unpacking actions/runner {version}"));
    let st = Command::new("tar")
        .args(["-xzf", &tarball, "-C"])
        .arg(&rd)
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("unpacking the runner failed".into());
    }
    let mut token = std::env::var("RUNNER_REG_TOKEN").unwrap_or_default();
    if token.is_empty() {
        token = rpassword::prompt_password(
            "Registration token (Settings > Actions > Runners > New self-hosted runner): ",
        )
        .map_err(|e| e.to_string())?;
    }
    if token.trim().is_empty() {
        return Err("registration token is empty".into());
    }
    let host = crate::host::hostname();
    let name = name
        .map(String::from)
        .unwrap_or_else(|| format!("{host}-{inst}"));
    // Labels name what a job may ask for, never which host or which member runs it: every host
    // that serves a repository carries the same labels, so CI_RUNS_ON needs no change when a
    // host is added. The repository label (`labels`, from `add`) stands in for the instance.
    // The host's own labels (config key labels; "lab" by default) come first.
    let conf = crate::sys::Conf::parse(
        &fs::read_to_string(&crate::host::Paths::get().conf).unwrap_or_default(),
    );
    let base = base_labels(&conf);
    let all = match labels.filter(|l| !l.is_empty()) {
        Some(l) => format!("{base},{l}"),
        // a runner key names the repository already; before 0.10 the instance stood for it
        None if crate::target::valid_key(&inst) => base.clone(),
        None => format!("{base},{inst}"),
    };
    crate::host::say(&format!(
        "runyard: registering: url={url} name={name} labels=self-hosted,Linux,X64,{all}{}",
        if url.trim_end_matches('/').matches('/').count() == 3 {
            format!(" runner group {}", crate::orggroup::GROUP)
        } else {
            String::new()
        }
    ));
    // an organization's runners go to runyard's runner group, which selects the repositories
    let group: &[&str] = match crate::target::Target::from_url(url) {
        Some(crate::target::Target::Org { .. }) => &["--runnergroup", crate::orggroup::GROUP],
        _ => &[],
    };
    let st = Command::new("./config.sh")
        .args([
            "--unattended",
            "--url",
            url,
            "--name",
            &name,
            "--labels",
            &all,
        ])
        .args(group)
        .args(if direct.is_some() {
            &["--disableupdate"][..]
        } else {
            &[][..]
        })
        .arg("--work")
        .arg(&wd)
        .arg("--replace")
        .current_dir(&rd)
        .env("ACTIONS_RUNNER_INPUT_TOKEN", token.trim())
        .env_remove("RUNNER_REG_TOKEN")
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("cannot run config.sh: {e}"))?;
    if !st.success() {
        return Err(format!("config.sh failed ({st})"));
    }
    // The hooks, through the runner's .env (read at its start); lines already there stay once.
    let env_path = rd.join(".env");
    let mut env = fs::read_to_string(&env_path).unwrap_or_default();
    for line in listener::ENV_LINES {
        if !env.lines().any(|l| l == line) {
            if !env.is_empty() && !env.ends_with('\n') {
                env.push('\n');
            }
            env.push_str(line);
            env.push('\n');
        }
    }
    fs::write(&env_path, env).map_err(|e| format!("cannot write {}: {e}", env_path.display()))?;
    crate::host::say(&format!("runyard: registered {name}"));
    Ok(0)
}

/// Run a `runyard host ...` step as the runner's user (never as root in its directory).
pub fn as_runner(inst: &str, args: &[&str]) -> Result<(), String> {
    let user = crate::instance::user_of(inst);
    let home =
        crate::host::clerk::hooks::passwd_home(&user).ok_or_else(|| format!("no user {user}"))?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let st = Command::new("runuser")
        .args(["-u", &user, "--"])
        .arg(&exe)
        .arg("host")
        .args(args)
        .current_dir(&home)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .env("LANG", "C.UTF-8")
        .env("HOME", &home)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("cannot run as {user}: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!(
            "runyard host {} as {user} failed ({st})",
            args.join(" ")
        ))
    }
}

pub fn verify_sha256(path: &Path, want: &str) -> Result<(), String> {
    let o = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|e| format!("cannot run sha256sum: {e}"))?;
    let got = String::from_utf8_lossy(&o.stdout);
    if !o.status.success() {
        return Err(format!(
            "{} missing or unreadable; run the bootstrap first",
            path.display()
        ));
    }
    if got.split_whitespace().next() != Some(want) {
        return Err(format!(
            "SHA-256 of {} does not match runner.lock",
            path.display()
        ));
    }
    Ok(())
}

/// GitHub's id of the registration in a runner's home (its .runner), if it can be read.
fn registration_id(home: &Path) -> Option<u64> {
    let t = fs::read_to_string(home.join("actions-runner").join(".runner")).ok()?;
    crate::instance::parse_runner_file(&t).ok()?.id
}

/// Another runner of this host that holds the same registration on GitHub as `inst` (the same
/// id), if there is one. A runner is registered with --replace under the machine's name
/// (`<machine>-<n>`), so a repository renamed on GitHub is still the repository the old name's
/// runners are registered to: the new name's runner takes their registration over, id and all.
/// Unregistering the old one on GitHub would then delete the new one's.
pub fn holder_of_same_registration(root: &Path, inst: &str) -> Option<String> {
    let id = registration_id(&root.join(inst))?;
    let mut others: Vec<String> = fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n != inst && crate::target::valid_instance(n))
        .filter(|n| registration_id(&root.join(n)) == Some(id))
        .collect();
    others.sort();
    others.into_iter().next()
}

/// Unregister (with the removal token, given to config.sh in its environment), remove the unit,
/// and with `purge` delete the user and its home. A registration that another runner of this
/// host holds too ([`holder_of_same_registration`]) is only forgotten here: it is that runner's.
pub fn remove_instance(
    p: &Paths,
    inst: &str,
    purge: bool,
    token: Option<&str>,
    out: &mut dyn crate::host::Out,
) -> Result<(), String> {
    let root = runner_root(p)?;
    let user = crate::instance::user_of(inst);
    let rd = root.join(inst).join("actions-runner");
    uninstall_unit(p, &root, inst, out);
    let holder = rd
        .join(".runner")
        .is_file()
        .then(|| holder_of_same_registration(&root, inst))
        .flatten();
    if let Some(other) = holder {
        out.line(&format!(
            "its registration on GitHub is also {}'s (registered later under the same name to the same repository, which was renamed or moved): left on GitHub, forgotten here only",
            crate::instance::display_of(&other)
        ));
        let st = Command::new("runuser")
            .args(["-u", &user, "--", "./config.sh", "remove", "--local"])
            .current_dir(&rd)
            .env_clear()
            .env("PATH", SAFE_PATH)
            .env("LANG", "C.UTF-8")
            .env("HOME", root.join(inst))
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("cannot run config.sh remove --local: {e}"))?;
        if !st.success() {
            return Err(format!("config.sh remove --local failed ({st})"));
        }
    } else if rd.join(".runner").is_file() {
        let t = token.ok_or("a removal token is needed to unregister the runner")?;
        out.line("unregistering the runner from GitHub");
        let st = Command::new("runuser")
            .args(["-u", &user, "--", "./config.sh", "remove"])
            .current_dir(&rd)
            .env_clear()
            .env("PATH", SAFE_PATH)
            .env("LANG", "C.UTF-8")
            .env("HOME", root.join(inst))
            .env("ACTIONS_RUNNER_INPUT_TOKEN", t)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("cannot run config.sh remove: {e}"))?;
        if !st.success() {
            return Err(format!("config.sh remove failed ({st})"));
        }
    } else {
        out.line(&format!(
            "{} is not registered; nothing to unregister",
            rd.display()
        ));
    }
    let _ = fs::remove_file(p.records.join(format!("{inst}.json")));
    if purge {
        out.line(&format!(
            "deleting user {user} and {}",
            root.join(inst).display()
        ));
        let _ = sys::capture("pkill", &["-KILL", "-u", &user]);
        let _ = sys::capture("userdel", &["--remove", &user]);
        let _ = fs::remove_dir_all(root.join(inst));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registration_two_runners_hold_is_found() {
        let d = std::env::temp_dir().join(format!("runyard-shared-reg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let runner = |inst: &str, id: u64, url: &str| {
            let a = d.join(inst).join("actions-runner");
            fs::create_dir_all(&a).unwrap();
            fs::write(
                a.join(".runner"),
                format!("\u{feff}{{\"agentId\": {id}, \"agentName\": \"m-1\", \"gitHubUrl\": \"{url}\"}}"),
            )
            .unwrap();
        };
        // the old name's runner, and the renamed repository's, which took it over (same id)
        runner("o.old.1", 7, "https://github.com/o/old");
        runner("o.new.1", 7, "https://github.com/o/new");
        // another repository's runner #1: the same name on GitHub, another registration
        runner("o.other.1", 8, "https://github.com/o/other");
        assert_eq!(
            holder_of_same_registration(&d, "o.old.1").as_deref(),
            Some("o.new.1")
        );
        assert_eq!(holder_of_same_registration(&d, "o.other.1"), None);
        assert_eq!(holder_of_same_registration(&d, "o.none.1"), None);
        let _ = fs::remove_dir_all(&d);
    }

    const INST: &str = "acme.app.1";

    fn host(name: &str) -> (PathBuf, Paths, PathBuf) {
        let d = std::env::temp_dir().join(format!("runyard-inst-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let p = Paths::under(&d);
        let root = d.join("srv/runyard");
        fs::create_dir_all(p.conf.parent().unwrap()).unwrap();
        fs::write(&p.conf, format!("RUNYARD_ROOT={}\n", root.display())).unwrap();
        fs::create_dir_all(&p.systemd_dir).unwrap();
        (d, p, root)
    }

    #[test]
    fn installing_a_unit_writes_the_template_the_drop_in_and_the_record() {
        let (_d, p, root) = host("install");
        let u = install_unit(&p, &root, INST).unwrap();
        assert_eq!(u, crate::instance::unit_for(INST));
        assert!(p.systemd_dir.join(embedded::TEMPLATE_UNIT_NAME).is_file());
        let dropin =
            fs::read_to_string(p.systemd_dir.join(format!("{u}.d/instance.conf"))).unwrap();
        assert_eq!(
            dropin,
            instance_dropin(INST, &root.join(INST).join("actions-runner"))
        );
        assert!(dropin.contains(&format!("User={}\n", crate::instance::user_of(INST))));
        assert_eq!(
            fs::read_to_string(p.records.join(format!("{INST}.unit"))).unwrap(),
            format!("{u}\n")
        );
        assert_eq!(unit(&p, &root, INST).as_deref(), Some(u.as_str()));
    }

    #[test]
    fn the_template_a_host_already_has_is_not_overwritten() {
        let (_d, p, root) = host("template");
        let t = p.systemd_dir.join(embedded::TEMPLATE_UNIT_NAME);
        fs::write(&t, "kept\n").unwrap();
        install_unit(&p, &root, INST).unwrap();
        assert_eq!(fs::read_to_string(&t).unwrap(), "kept\n");
    }

    #[test]
    fn a_drop_in_a_job_or_an_old_release_changed_is_written_again() {
        let (_d, p, root) = host("refresh");
        let u = install_unit(&p, &root, INST).unwrap();
        let f = p.systemd_dir.join(format!("{u}.d/instance.conf"));
        fs::write(&f, "[Service]\nUser=root\n").unwrap();
        refresh_dropin(&p, &u).unwrap();
        assert_eq!(
            fs::read_to_string(&f).unwrap(),
            instance_dropin(INST, &root.join(INST).join("actions-runner"))
        );
    }

    #[test]
    fn refreshing_leaves_units_without_a_drop_in_and_other_names_alone() {
        let (_d, p, _root) = host("refresh-none");
        // no drop-in: nothing is written
        let u = crate::instance::unit_for(INST);
        refresh_dropin(&p, &u).unwrap();
        assert!(!p.systemd_dir.join(format!("{u}.d")).exists());
        // not a runner unit, or a key that is not valid: nothing is read or written
        for other in [
            "ssh.service",
            "runyard-runner@../../x.service",
            "runyard-runner@.service",
        ] {
            refresh_dropin(&p, other).unwrap();
        }
        assert_eq!(fs::read_dir(&p.systemd_dir).unwrap().count(), 0);
    }

    #[test]
    fn without_the_config_file_the_runner_root_is_an_error() {
        let (_d, p, _root) = host("noconf");
        fs::remove_file(&p.conf).unwrap();
        assert!(
            runner_root(&p)
                .unwrap_err()
                .contains("run the bootstrap first")
        );
    }

    #[test]
    fn a_download_is_checked_against_its_sha256() {
        let (d, _p, _root) = host("sha");
        let f = d.join("runner.tar.gz");
        fs::write(&f, b"abc").unwrap();
        // SHA-256 of "abc"
        let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(verify_sha256(&f, good), Ok(()));
        assert!(
            verify_sha256(&f, &"0".repeat(64))
                .unwrap_err()
                .contains("does not match")
        );
        assert!(
            verify_sha256(&d.join("missing"), good)
                .unwrap_err()
                .contains("missing")
        );
    }
}
