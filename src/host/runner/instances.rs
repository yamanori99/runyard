//! Runner instances on the host, below `runyard add` and `remove`: the instance user, the
//! runner's registration (run as that user), and its systemd unit, which root writes from its own
//! template without running anything from the runner's directory. That directory belongs to the
//! instance user, so any job can change what is in it (svc.sh, the unit template, .service); root
//! neither executes those files nor takes a unit name from them unchecked.
//!
//!   /etc/runyard/instances/<inst>.unit   root-owned record of the unit name
//!   /etc/systemd/system/<unit>              written from systemd/runner.service.in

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

/// Record the unit of every instance installed by svc.sh before root-owned records existed, so
/// that nothing later takes the name from the runner directory.
pub fn adopt_all(p: &Paths, out: &mut dyn crate::host::Out) {
    let Ok(root) = runner_root(p) else { return };
    let Ok(rd) = fs::read_dir(&root) else { return };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| crate::target::valid_instance(n))
        .collect();
    names.sort();
    for inst in names {
        if p.records.join(format!("{inst}.unit")).is_file() {
            continue;
        }
        if let Some(u) = unit(p, &root, &inst)
            && record(p, &inst, &u).is_ok()
        {
            out.line(&format!("recorded the unit of {inst}: {u}"));
        }
    }
}

/// The unit file text for `inst` from `template`.
pub fn render_unit(template: &str, inst: &str, runner_dir: &Path) -> String {
    template
        .replace(
            "{{Description}}",
            &format!("GitHub Actions runner (runyard instance {inst})"),
        )
        .replace("{{User}}", &crate::instance::user_of(inst))
        .replace("{{RunnerRoot}}", &runner_dir.display().to_string())
}

fn release_file(p: &Paths, name: &str, fallback: &str) -> String {
    fs::read_to_string(p.opt.join("current/systemd").join(name)).unwrap_or_else(|_| fallback.into())
}

/// The drop-in of a template runner: what differs per runner (user, directory, how it starts),
/// written by root from the instance name and its root-owned record, never from the runner's
/// directory. A runner registered with --disableupdate runs its listener directly (listener.rs);
/// one registered before 0.18 runs runsvc.sh and updates itself.
pub fn instance_dropin(inst: &str, runner_dir: &Path, start: listener::Start) -> String {
    let (unit_extra, service) = match start {
        listener::Start::Direct => (
            listener::DIRECT_UNIT_LINES.to_string(),
            listener::direct_service_lines(runner_dir),
        ),
        listener::Start::Service => (
            String::new(),
            format!("ExecStart={}/runsvc.sh\n", runner_dir.display()),
        ),
    };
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
    let text = instance_dropin(inst, &rd, listener::info(p, inst).start);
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
    if crate::instance::is_template_unit(&u) {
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
            instance_dropin(inst, &rd, listener::info(p, inst).start).as_bytes(),
            0o644,
        )
        .map_err(|e| e.to_string())?;
        record(p, inst, &u)?;
        return Ok(u);
    }
    let path = p.systemd_dir.join(&u);
    if !path.exists() {
        let t = release_file(p, "runner.service.in", embedded::RUNNER_UNIT_TEMPLATE);
        write_atomic(&path, render_unit(&t, inst, &rd).as_bytes(), 0o644)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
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
        return;
    };
    out.line(&format!("stopping and removing {u}"));
    let _ = sys::capture("systemctl", &["disable", "--now", &u]);
    if !crate::instance::is_template_unit(&u) {
        let _ = fs::remove_file(p.systemd_dir.join(&u));
    }
    let _ = fs::remove_dir_all(p.systemd_dir.join(format!("{u}.d")));
    let _ = fs::remove_file(rec);
    // the slice of its repository, once no runner is in it (also a slice of a name before 0.10)
    super::slices::prune(p);
    let _ = sys::capture("systemctl", &["daemon-reload"]);
    // a unit that ended in "failed" stays listed (not-found failed) until this
    let _ = sys::capture("systemctl", &["reset-failed", &u]);
}

/// Install the unit of a registered runner with the drop-in of the release in use, and start it.
pub fn enable_service(p: &Paths, inst: &str) -> Result<String, String> {
    let root = runner_root(p)?;
    let rd = root.join(inst).join("actions-runner");
    if !rd.join(".runner").is_file() {
        return Err(format!("{} is not registered", rd.display()));
    }
    let u = install_unit(p, &root, inst)?;
    if !crate::instance::is_template_unit(&u) {
        // before 0.10: the hardening is a drop-in of each unit (the template has it built in)
        let d = p.systemd_dir.join(format!("{u}.d"));
        mkdir_mode(&d, 0o755).map_err(|e| e.to_string())?;
        let dropin = release_file(p, "runner-hardening.conf", embedded::RUNNER_DROPIN);
        write_atomic(&d.join("runyard.conf"), dropin.as_bytes(), 0o644)
            .map_err(|e| e.to_string())?;
    }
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
        println!("runyard: user {user} already exists; checking its directories");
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
    println!(
        "runyard: instance {inst}: user {user}, home {}",
        home.display()
    );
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
    println!("runyard: unpacking actions/runner {version}");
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
    println!(
        "runyard: registering: url={url} name={name} labels=self-hosted,Linux,X64,{all}{}",
        if url.trim_end_matches('/').matches('/').count() == 3 {
            format!(" runner group {}", crate::orggroup::GROUP)
        } else {
            String::new()
        }
    );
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
    for line in [
        "ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/runyard/hooks/job-started.sh",
        "ACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/runyard/hooks/job-completed.sh",
        "LANG=C.UTF-8",
    ] {
        if !env.lines().any(|l| l == line) {
            if !env.is_empty() && !env.ends_with('\n') {
                env.push('\n');
            }
            env.push_str(line);
            env.push('\n');
        }
    }
    fs::write(&env_path, env).map_err(|e| format!("cannot write {}: {e}", env_path.display()))?;
    prepare_runner()?;
    println!("runyard: registered {name}");
    Ok(0)
}

/// As the runner's own user, after root has removed the unit: delete `.service`, the marker that
/// actions/runner's svc.sh left in the runner directory. While it exists, `config.sh remove`
/// refuses with "Uninstall service first" (ConfigurationStore.IsServiceConfigured, v2.339.0);
/// svc.sh uninstall deletes it the same way. Only that file; nothing else is touched.
pub fn forget_service() -> Result<i32, String> {
    let me = crate::host::clerk::hooks::user_name().ok_or("cannot determine the current user")?;
    if crate::instance::instance_of_user(&me).is_none() {
        return Err(format!(
            "must run as a runner user of runyard (current: {me})"
        ));
    }
    let home = crate::host::clerk::hooks::passwd_home(&me).ok_or("no home directory in passwd")?;
    let f = home.join("actions-runner/.service");
    match fs::remove_file(&f) {
        Ok(()) => {
            println!("runyard: removed {} (left by svc.sh)", f.display());
            Ok(0)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(format!("cannot remove {}: {e}", f.display())),
    }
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

/// As the runner's own user: put the service script where the unit runs it. actions/runner ships
/// it as bin/runsvc.sh, and its svc.sh copies it to the runner directory (the script works from
/// the directory it is in); svc.sh is not used here, so this does the same. Done by the runner
/// user, never by root: the directory is writable by every job of the runner.
pub fn prepare_runner() -> Result<i32, String> {
    let me = crate::host::clerk::hooks::user_name().ok_or("cannot determine the current user")?;
    if crate::instance::instance_of_user(&me).is_none() {
        return Err(format!(
            "must run as a runner user of runyard (current: {me})"
        ));
    }
    let home = crate::host::clerk::hooks::passwd_home(&me).ok_or("no home directory in passwd")?;
    let rd = home.join("actions-runner");
    let from = rd.join("bin/runsvc.sh");
    let data = fs::read(&from).map_err(|e| format!("cannot read {}: {e}", from.display()))?;
    let to = rd.join("runsvc.sh");
    if fs::read(&to).is_ok_and(|d| d == data) {
        return Ok(0);
    }
    let tmp = rd.join(format!(".runsvc.sh.{}", std::process::id()));
    fs::write(&tmp, &data).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, &to).map_err(|e| format!("cannot write {}: {e}", to.display()))?;
    println!("runyard: installed {} (from bin/runsvc.sh)", to.display());
    Ok(0)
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

/// Unregister (with the removal token, given to config.sh in its environment), remove the unit,
/// and with `purge` delete the user and its home.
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
    if rd.join(".runner").is_file() {
        let t = token.ok_or("a removal token is needed to unregister the runner")?;
        as_runner(inst, &["forget-service"])?;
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
