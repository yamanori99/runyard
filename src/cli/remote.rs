//! `--host <name>`: run on your own machine (e.g. the Mac), drive the runner host over SSH.
//! Tokens come from gh on your machine, travel over SSH into a private file on the host's
//! tmpfs, and are deleted by the host as soon as they are read. Nothing is left on the host.

use crate::cli::admin::RUNS_ON;
use crate::registration_token::{self, Kind};
use crate::run::{Captured, Interactive};
use crate::target::Target;

enum Said {
    Ok,
    Warn,
    Aside,
}

/// One line, said at once (between remote commands that write to the terminal themselves).
fn said(how: Said, text: &str) {
    let mut rp = crate::report::Report::stdout(false);
    match how {
        Said::Ok => rp.ok(text),
        Said::Warn => rp.warn(text),
        Said::Aside => rp.aside(text),
    }
}

/// Quote for the remote POSIX shell.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

fn remote_cmd(args: &[String]) -> String {
    args.iter()
        .map(|a| sh_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run `sudo runyard <args>` on the host (the name every host version has) with a terminal (for sudo's password prompt).
fn ssh_sudo(host: &str, args: &[String]) -> Result<i32, String> {
    let mut full = vec!["sudo".to_string(), "runyard".to_string()];
    full.extend_from_slice(args);
    let st = Interactive::ssh(host, &remote_cmd(&full)).status()?;
    Ok(st.code().unwrap_or(1))
}

fn ssh_capture(host: &str, cmd: &str, stdin: Option<&str>) -> Result<String, String> {
    let c = Captured::ssh(host, cmd)?;
    let o = match stdin {
        Some(data) => c.output_with_input(data.as_bytes())?,
        None => c.output()?,
    };
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(format!(
            "ssh {host} failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

/// Put a token into a fresh 0600 file in /dev/shm on the host; returns its path.
fn upload_token(host: &str, tok: &str) -> Result<String, String> {
    upload_private(host, &format!("{tok}\n"))
}

/// Put `data` into a fresh 0600 file in /dev/shm on the host (tmpfs); returns its path.
pub fn upload_private(host: &str, data: &str) -> Result<String, String> {
    let cmd = r#"umask 077 && f=$(mktemp /dev/shm/runyard-token.XXXXXXXX) && cat > "$f" && printf %s "$f""#;
    let path = ssh_capture(host, cmd, Some(data))?.trim().to_string();
    if path.starts_with("/dev/shm/runyard-token.") && !path.contains(char::is_whitespace) {
        Ok(path)
    } else {
        Err(format!(
            "unexpected answer from the host while storing the token: '{path}'"
        ))
    }
}

fn token_args(
    host: &str,
    target: &Target,
    kind: Kind,
) -> Result<(Vec<String>, Option<TokenFile>), String> {
    match registration_token::from_gh(target, kind, None) {
        Ok(tok) => {
            said(
                Said::Aside,
                &format!(
                    "got the {} for {} from gh on this machine",
                    if kind == Kind::Registration {
                        "registration token"
                    } else {
                        "removal token"
                    },
                    target.display()
                ),
            );
            let f = upload_token(host, &tok)?;
            Ok((
                vec!["--token-file".into(), f.clone()],
                Some(TokenFile {
                    host: host.to_string(),
                    path: f,
                }),
            ))
        }
        Err(e) => {
            said(
                Said::Warn,
                &format!(
                    "could not get the token with gh on this machine ({e}); the host will ask for it"
                ),
            );
            Ok((vec![], None))
        }
    }
}

/// A token file on the host. Deleted when this goes out of scope, also when the command fails
/// early with an error (the host normally deletes it as soon as it has read it).
pub struct TokenFile {
    host: String,
    path: String,
}

impl TokenFile {
    pub fn path(&self) -> &str {
        &self.path
    }
    /// A file the caller uploaded with `upload_private`.
    pub fn new(host: &str, path: String) -> TokenFile {
        TokenFile {
            host: host.to_string(),
            path,
        }
    }
}

/// A token from gh on this machine, in a private file on the host. Unlike `add --host`, no
/// prompt on the host is offered instead: sync runs unattended there.
pub fn token_file(host: &str, target: &Target, kind: Kind) -> Result<TokenFile, String> {
    let tok = registration_token::from_gh(target, kind, None)?;
    let path = upload_token(host, &tok)?;
    Ok(TokenFile::new(host, path))
}

impl Drop for TokenFile {
    fn drop(&mut self) {
        let _ = ssh_capture(&self.host, &format!("rm -f {}", sh_quote(&self.path)), None);
    }
}

pub const SRC: &str = "/opt/runyard/src";

/// Shell script run on the host (as the admin user, with your ssh-agent forwarded) to get or
/// update the host's checkout of runyard. A checkout of another origin (runyard moved, or a fork)
/// is switched to the new origin in place, as the admin user who owns it (no sudo, which would ask
/// for a password in the middle of the output); its old commit is kept as the branch
/// `before-<time>`. GitHub's SSH host keys come from https://api.github.com/meta
/// over HTTPS, so the first clone does not have to trust an unknown key. Prints one summary line.
pub fn fetch_script(repo_url: &str, at: Option<&crate::builds::Build>) -> String {
    use crate::builds::Build;
    // A release: the checkout is put at its tag (detached), so the host's files and the program
    // come from one commit; a development build: at its commit of the default branch, the same
    // way. None (no program is delivered): the head of the default branch.
    let sync = match at {
        Some(Build::Release(t)) => format!(
            r#"git -C "$d" fetch -q --prune --tags origin
  git -C "$d" checkout -q -f --detach "refs/tags/{t}""#
        ),
        Some(Build::Dev(c)) => format!(
            r#"git -C "$d" fetch -q --prune origin
  git -C "$d" checkout -q -f --detach {c}"#
        ),
        None => r#"if ! git -C "$d" symbolic-ref -q HEAD >/dev/null; then
    git -C "$d" fetch -q --prune origin
    git -C "$d" remote set-head origin -a >/dev/null
    br=$(git -C "$d" symbolic-ref --short refs/remotes/origin/HEAD | sed 's#^origin/##')
    git -C "$d" checkout -q -f -B "$br" "origin/$br"
    git -C "$d" branch -q -u "origin/$br"
  fi
  git -C "$d" pull -q --ff-only --prune"#
            .to_string(),
    };
    let after_clone = match at {
        Some(Build::Release(t)) => {
            format!(r#"git -C "$d" checkout -q -f --detach "refs/tags/{t}""#)
        }
        Some(Build::Dev(c)) => format!(r#"git -C "$d" checkout -q -f --detach {c}"#),
        None => ":".to_string(),
    };
    format!(
        r#"set -eu
d={src}
mkdir -p ~/.ssh && chmod 700 ~/.ssh
if ! ssh-keygen -F github.com >/dev/null 2>&1; then
  curl -fsSL https://api.github.com/meta | python3 -c 'import json,sys; [print("github.com", k) for k in json.load(sys.stdin)["ssh_keys"]]' >> ~/.ssh/known_hosts
  echo "added GitHub's SSH host keys (from https://api.github.com/meta)"
fi
if [ -d "$d/.git" ]; then
  was=$(git -C "$d" remote get-url origin 2>/dev/null || true)
  if [ "$was" != {url} ]; then
    keep="before-$(date -u +%Y%m%dT%H%M%SZ)"
    git -C "$d" branch -f "$keep" HEAD
    git -C "$d" remote set-url origin {url}
    git -C "$d" fetch -q --prune origin
    git -C "$d" remote set-head origin -a >/dev/null
    br=$(git -C "$d" symbolic-ref --short refs/remotes/origin/HEAD | sed 's#^origin/##')
    git -C "$d" checkout -q -f -B "$br" "origin/$br"
    git -C "$d" branch -q -u "origin/$br"
    git -C "$d" clean -fdq
    echo "switched $d from $was to {url}; the old commit is kept as branch $keep"
  fi
fi
if [ -d "$d/.git" ]; then
  if [ "$(git -C "$d" config --bool core.sparseCheckout 2>/dev/null)" = "true" ]; then
    git -C "$d" sparse-checkout disable
    echo "turned off sparse checkout of $d (bootstrap needs the whole tree)"
  fi
  old=$(git -C "$d" rev-parse --short HEAD)
  {sync}
  new=$(git -C "$d" rev-parse --short HEAD)
  if [ "$old" = "$new" ]; then what="already at"; else what="updated $old ->"; fi
else
  if [ ! -d "$d" ] && ! sudo -n install -d -o "$(id -un)" -g "$(id -gn)" -m 0755 "$d" 2>/dev/null; then
    echo "RUNYARD-NEEDS-DIR"
    exit 3
  fi
  git clone -q {url} "$d"
  {after_clone}
  what="cloned at"
fi
echo "RUNYARD-FETCH $what $(git -C "$d" log -1 --format='%h %s')"
echo "RUNYARD-STATE $(git -C "$d" rev-parse HEAD) $(cat /opt/runyard/bootstrapped-commit 2>/dev/null || echo none)""#,
        src = SRC,
        url = sh_quote(repo_url),
        sync = sync,
        after_clone = after_clone,
    )
}

pub struct Prepare<'a> {
    pub title: &'a str,
    pub repo_url: String,
    pub verbose: bool,
    pub force: bool,
    pub drain_timeout: Option<u64>,
    /// Skip bootstrap.sh when the host has already applied the checkout's commit (update without --full).
    pub skip_if_current: bool,
    /// What the host gets: a release, or the development build of a commit; checked here,
    /// delivered, and checked again on the host (nothing is built there).
    pub build: crate::builds::Build,
    /// `sync`: the host command (run as root) that applies the rest of the sync. It runs under
    /// the same sudo as the update, in place of doctor, so the password is asked once and the
    /// host is checked after every change, not between them. Its exit is returned.
    pub then: Option<String>,
}

/// `init`, and `sync` for a host before `host install`: key login, repository, bootstrap (which drains runners first on a
/// live host and brings them back), then doctor.
pub fn prepare(host: &str, o: &Prepare) -> Result<i32, String> {
    let st = crate::ui::Style::detect();
    let mut rp = crate::report::Report::stdout(o.verbose);
    rp.heading(host, Some(&format!("runyard {}", o.title)));

    let batch = Captured::ssh(host, "true")?.succeeds();
    if batch {
        rp.ok("SSH key login");
    } else {
        rp.aside(&format!(
            "key login to {host} does not work yet; running ssh-copy-id (asks for the password once)"
        ));
        rp.flush();
        let s2 = Interactive::program("ssh-copy-id", &[host]).status()?;
        if !s2.success() {
            return Err(format!(
                "ssh-copy-id {host} failed; check that `ssh {host}` reaches the machine"
            ));
        }
        rp.ok("SSH key login set up");
    }
    rp.flush();

    let current = fetch(host, &o.repo_url, Some(&o.build), &mut rp)?;
    if o.skip_if_current && current {
        rp.ok("host has already applied this commit; bootstrap skipped (--full runs it anyway)");
        rp.flush();
        if let Some(then) = &o.then {
            return Ok(Interactive::ssh(host, &format!("sudo {then}"))
                .status()?
                .code()
                .unwrap_or(1));
        }
        let code = doctor(host, false, false)?;
        let _ = if code == 0 {
            rp.verdict(true, &format!("{host} is up to date"), None)
        } else {
            rp.verdict(
                false,
                &format!("doctor reported a problem on {host}; see above"),
                None,
            )
        };
        return Ok(code);
    }

    let mut flags = String::new();
    if o.verbose {
        flags.push_str(" --verbose");
    }
    if o.force {
        flags.push_str(" --force");
    }
    if let Some(t) = o.drain_timeout {
        flags.push_str(&format!(" --drain-timeout {t}"));
    }
    if st.color {
        flags.insert_str(0, " --color");
    }
    if st.unicode {
        flags.insert_str(0, " --utf8");
    }
    // One ssh session, so sudo asks for the password once. run-update.sh starts bootstrap.sh as a
    // unit on the host and shows its output: ending this session does not end the update.
    deliver(
        host,
        &o.build,
        &crate::builds::shown(&o.build, None),
        &mut rp,
    )?;
    // The update and doctor run under one sudo, so the password is asked once, however long the
    // update waits for jobs (sudo's own timeout once asked for it again after a long drain, and
    // doctor did not run). $HOME is the login user's, expanded before sudo.
    let cmd = update_command(&flags, o.then.as_deref());
    let status = Interactive::ssh(host, &cmd).status()?;
    let code = status.code().unwrap_or(1);
    if o.then.is_none() {
        verdict(&mut rp, host, code);
    }
    Ok(code)
}

/// The command `prepare` runs on the host: the update, then doctor (or `then`), under one sudo.
fn update_command(flags: &str, then: Option<&str>) -> String {
    let after = match then {
        Some(t) => t.to_string(),
        None => format!("echo; runyard doctor || exit {DOCTOR_FAILED}"),
    };
    format!(
        "sudo sh -c \"bash {SRC}/host/run-update.sh --prebuilt '$HOME/.runyard-incoming'{flags} || exit {UPDATE_FAILED}; {after}\""
    )
}

/// The exit of the remote command when the update reported a problem.
const UPDATE_FAILED: i32 = 90;
/// The exit of the remote command when the update was done and doctor reported a problem.
const DOCTOR_FAILED: i32 = 91;

/// The last line of `init --host` (and of an old host's update), from the remote command's exit: what was done
/// and what was not, so that it can be trusted alone.
fn verdict(rp: &mut crate::report::Report, host: &str, code: i32) {
    let _ = match code {
        0 => rp.verdict(
            true,
            &format!("{host} is ready: updated, and doctor found no problem"),
            None,
        ),
        UPDATE_FAILED => rp.verdict(
            false,
            &format!("the update reported a problem on {host}; doctor was not run; see above"),
            None,
        ),
        DOCTOR_FAILED => rp.verdict(
            false,
            &format!("{host} was updated, but doctor reported a problem; see above"),
            Some(&format!("runyard doctor --host {host}")),
        ),
        n => rp.verdict(
            false,
            &format!(
                "no result from {host} (sudo or ssh ended with exit {n}); an update that started goes on there"
            ),
            Some(&format!("runyard sync --host {host} --watch")),
        ),
    };
}

/// Get or update the checkout on the host (/opt/runyard/src) with your ssh-agent forwarded for
/// this one call. True if the host has already applied the checkout's commit.
pub fn fetch(
    host: &str,
    repo_url: &str,
    tag: Option<&crate::builds::Build>,
    rp: &mut crate::report::Report,
) -> Result<bool, String> {
    // An SSH URL reaches GitHub through your forwarded agent; an HTTPS one (a public repository)
    // needs nothing.
    let over_ssh = repo_url.starts_with("git@") || repo_url.starts_with("ssh://");
    if over_ssh && !Captured::program("ssh-add", &["-l"]).succeeds() {
        return Err(
            "your ssh-agent holds no key, so GitHub cannot be reached through it; \
                    add one first (macOS: /usr/bin/ssh-add --apple-use-keychain ~/.ssh/id_ed25519)"
                .into(),
        );
    }
    // No terminal: the output is read line by line and shown as it comes, and nothing here may
    // wait for input. The one step that needs root, creating the checkout's directory on a new
    // host, runs afterwards in a session of its own where sudo's prompt can be seen.
    for attempt in 0..2 {
        match fetch_once(host, repo_url, tag, rp)? {
            Fetched::Done(current) => return Ok(current),
            Fetched::NeedsDir if attempt == 0 => {
                rp.aside(&format!(
                    "creating {SRC} on {host} (sudo may ask for your password on {host})"
                ));
                rp.flush();
                let made = Interactive::ssh(
                    host,
                    &format!("sudo install -d -o \"$(id -un)\" -g \"$(id -gn)\" -m 0755 {SRC}"),
                )
                .status()?;
                if !made.success() {
                    return Err(format!("could not create {SRC} on {host}"));
                }
            }
            Fetched::NeedsDir => break,
        }
    }
    Err(format!("could not create {SRC} on {host}"))
}

/// The hosts' archive of `build`, downloaded here and checked (SHA-256 and build provenance,
/// crate::dist), and what each check said.
pub fn fetch_for_hosts(
    build: &crate::builds::Build,
) -> Result<(crate::builds::Fetched, Vec<String>), String> {
    let checks = std::cell::RefCell::new(Vec::<String>::new());
    let f = crate::builds::fetch_build(build, crate::builds::HOST_TARGET, &|s| {
        checks.borrow_mut().push(s.to_string())
    })?;
    Ok((f, checks.take()))
}

/// Put a checked archive with SHA256SUMS and what it is (vX.Y.Z or dev@<commit>) into
/// ~/.runyard-incoming of the admin user on the host, where install-cli.sh checks it again and
/// installs it. It writes nothing here, so several hosts can be sent to at the same time.
pub fn copy_to_host(host: &str, f: &crate::builds::Fetched) -> Result<(), String> {
    let dir = "\"$HOME/.runyard-incoming\"";
    let put = |name: &str, bytes: &[u8]| -> Result<(), String> {
        let o = Captured::ssh(
            host,
            &format!("umask 077 && cat > {dir}/{}", sh_quote(name)),
        )?
        .output_with_input(bytes)?;
        if o.status.success() {
            Ok(())
        } else {
            Err(format!(
                "could not copy {name} to {host}: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ))
        }
    };
    let o = Captured::ssh(host, &format!("rm -rf {dir} && mkdir -m 0700 {dir}"))?.output()?;
    if !o.status.success() {
        return Err(format!(
            "could not prepare {dir} on {host}: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    let read = |p: std::path::PathBuf| {
        std::fs::read(&p).map_err(|e| format!("cannot read {}: {e}", p.display()))
    };
    put(&f.archive, &read(f.dir.join(&f.archive))?)?;
    put("SHA256SUMS", &read(f.dir.join("SHA256SUMS"))?)?;
    put("tag", format!("{}\n", f.build.token()).as_bytes())
}

/// What is said of a build, by `name`, that was checked here and copied to a host.
pub fn copied(name: &str) -> String {
    format!(
        "{name} checked ({}) and copied",
        if crate::builds::checks_provenance() {
            "SHA-256, provenance"
        } else {
            "SHA-256"
        }
    )
}

/// `fetch_for_hosts` and `copy_to_host` for one host. It says one line, the build by `name`
/// (each check with --verbose).
fn deliver(
    host: &str,
    build: &crate::builds::Build,
    name: &str,
    rp: &mut crate::report::Report,
) -> Result<(), String> {
    let (f, checks) =
        fetch_for_hosts(build).map_err(|e| format!("{e}; nothing was changed on {host}"))?;
    for c in checks {
        rp.detail(&c);
    }
    copy_to_host(host, &f)?;
    rp.detail(&format!("{} copied to {host}", f.archive));
    rp.ok(&copied(name));
    // the host's own output follows
    rp.flush();
    Ok(())
}

enum Fetched {
    Done(bool),
    NeedsDir,
}

fn fetch_once(
    host: &str,
    repo_url: &str,
    tag: Option<&crate::builds::Build>,
    rp: &mut crate::report::Report,
) -> Result<Fetched, String> {
    let mut current = false;
    let mut needs_dir = false;
    let status =
        Captured::ssh_with_agent(host, &fetch_script(repo_url, tag))?.each_line(|line| {
            if let Some(rest) = line.strip_prefix("RUNYARD-FETCH ") {
                rp.ok(&format!("runyard source {rest}"));
                rp.flush();
            } else if let Some(rest) = line.strip_prefix("RUNYARD-STATE ") {
                let mut w = rest.split_whitespace();
                current =
                    matches!((w.next(), w.next()), (Some(a), Some(b)) if a == b && a.len() >= 7);
            } else if line == "RUNYARD-NEEDS-DIR" {
                needs_dir = true;
            } else if !line.trim().is_empty() {
                // git's own lines: shown when it failed (or with --verbose)
                rp.emit(crate::report::Event::Output { text: line.into() });
            }
        })?;
    if needs_dir {
        return Ok(Fetched::NeedsDir);
    }
    if !status.success() {
        let e = format!("could not clone or update {SRC} on {host}");
        rp.fail(&e);
        rp.flush();
        return Err(e);
    }
    Ok(Fetched::Done(current))
}

pub fn passthrough(host: &str, args: Vec<String>) -> Result<i32, String> {
    ssh_sudo(host, &args)
}

/// The shell command that runs `runyard <args>` on a host: with --events where its runyard
/// knows it (this machine lays the events out), else as that runyard prints it.
fn events_cmd(args: &[String]) -> String {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let mut with = vec![cmd.to_string(), "--events".to_string()];
    with.extend(args.iter().skip(1).cloned());
    format!(
        "if runyard {} --events --help >/dev/null 2>&1; \
then sudo runyard {}; else sudo runyard {}; fi",
        sh_quote(cmd),
        remote_cmd(&with),
        remote_cmd(args)
    )
}

/// `runyard <args>` on a host, laid out here (a host of before writes its own lines; they are
/// shown as they are).
fn relayed(host: &str, args: &[String], rp: &mut crate::report::Report) -> Result<i32, String> {
    let mut relay = crate::report::Relay::over_ssh();
    let st = Interactive::ssh(host, &events_cmd(args)).each_piece(|b| relay.feed(rp, b))?;
    relay.end(rp);
    Ok(st.code().unwrap_or(1))
}

/// `doctor` on a host, laid out here.
pub fn doctor(host: &str, offline: bool, verbose: bool) -> Result<i32, String> {
    let mut args = vec!["doctor".to_string()];
    if offline {
        args.push("--offline".into());
    }
    if verbose {
        args.push("--verbose".into());
    }
    relayed(host, &args, &mut crate::report::Report::stdout(verbose))
}

/// `status` on a host, laid out here, under this machine's own version (a difference shows at a
/// glance).
pub fn status(host: &str, args: &[String], verbose: bool) -> Result<i32, String> {
    let mut rp = crate::report::Report::stdout(verbose);
    rp.heading(
        "this machine",
        Some(&format!("runyard {}", env!("RUNYARD_VERSION_LONG"))),
    );
    relayed(host, args, &mut rp)
}

pub struct RemoteAdd {
    pub target: Target,
    pub org: bool,
    pub instance: Option<String>,
    pub labels: Option<String>,
    pub set_runs_on: bool,
    pub reregister: bool,
    pub count: Option<u32>,
}

pub fn add(host: &str, o: &RemoteAdd) -> Result<i32, String> {
    // Ask GitHub here, with the user's own gh, before a registration token is requested; the host
    // checks again without credentials.
    if let Target::Repo { owner, repo } = &o.target {
        let out = Captured::gh(&[
            "api",
            &format!("repos/{owner}/{repo}"),
            "--jq",
            ".visibility",
        ])
        .output()?;
        let vis = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() {
            said(
                Said::Warn,
                &format!(
                    "could not ask GitHub with gh whether {owner}/{repo} is public; the host checks it (and refuses if it cannot tell)"
                ),
            );
        }
        if out.status.success() && vis == "public" {
            return Err(format!(
                "{owner}/{repo} is a public repository; lab runners are for private repositories. Anyone can open a pull request from a fork of a public repository, and its jobs would run on {host}; GitHub-hosted runners are free for public repositories. Nothing was changed."
            ));
        }
    }
    let (tok_args, file) = token_args(host, &o.target, Kind::Registration)?;
    // For scaling down (runners above --count): the host uses it only if it removes one, and
    // deletes it either way.
    let (rm_args, rm_file) = match o.count {
        Some(_) => {
            let (a, f) = token_args(host, &o.target, Kind::Removal)?;
            let a = a
                .into_iter()
                .map(|x| {
                    if x == "--token-file" {
                        "--removal-token-file".to_string()
                    } else {
                        x
                    }
                })
                .collect();
            (a, f)
        }
        None => (vec![], None),
    };
    let mut args = vec![
        "add".to_string(),
        match &o.target {
            Target::Repo { owner, repo } => format!("{owner}/{repo}"),
            Target::Org { org } => org.clone(),
        },
    ];
    if o.org {
        args.push("--org".into());
    }
    if let Some(i) = &o.instance {
        args.extend(["--instance".into(), i.clone()]);
    }
    if let Some(l) = &o.labels {
        args.extend(["--labels".into(), l.clone()]);
    }
    if o.reregister {
        args.push("--reregister".into());
    }
    if let Some(n) = o.count {
        args.extend(["--count".into(), n.to_string()]);
    }
    args.extend(tok_args);
    args.extend(rm_args);
    let code = ssh_sudo(host, &args)?;
    drop(file);
    drop(rm_file);
    if code != 0 {
        return Ok(code);
    }
    if o.set_runs_on {
        match &o.target {
            Target::Repo { owner, repo } => {
                let st = Interactive::gh(&[
                    "variable",
                    "set",
                    "CI_RUNS_ON",
                    "--repo",
                    &format!("{owner}/{repo}"),
                    "--body",
                    RUNS_ON,
                ])
                .status()?;
                if !st.success() {
                    return Err(
                        "the runner was added, but setting CI_RUNS_ON with gh failed".into(),
                    );
                }
                said(
                    Said::Ok,
                    &format!(
                        "set CI_RUNS_ON={RUNS_ON} in {owner}/{repo}; its jobs now go to the lab runner"
                    ),
                );
            }
            Target::Org { .. } => said(
                Said::Aside,
                "--set-runs-on applies to repositories only; set CI_RUNS_ON in each repository",
            ),
        }
    }
    Ok(0)
}

pub struct RemoteRemove {
    pub instance: String,
    pub repo: Option<Target>,
    pub purge: bool,
    pub yes: bool,
    pub idle_only: bool,
}

pub fn remove(host: &str, o: &RemoteRemove) -> Result<i32, String> {
    let target = match &o.repo {
        Some(t) => Some(t.clone()),
        None if o.instance.contains('/') => Some(Target::parse(&o.instance, false)?),
        None => {
            let path = format!("/etc/runyard/instances/{}.json", o.instance);
            match ssh_capture(host, &format!("cat {}", sh_quote(&path)), None) {
                Ok(text) => serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.get("url")
                            .and_then(|u| u.as_str())
                            .and_then(Target::from_url)
                    }),
                Err(_) => None,
            }
        }
    };
    let (tok_args, file) = match &target {
        Some(t) => token_args(host, t, Kind::Removal)?,
        None => {
            said(
                Said::Warn,
                &format!(
                    "no record of which repository {} is registered to (pass --repo <owner>/<repo>); the host will ask for the removal token",
                    o.instance
                ),
            );
            (vec![], None)
        }
    };
    let mut args = vec!["remove".to_string(), o.instance.clone()];
    if o.purge {
        args.push("--purge".into());
    }
    if o.yes {
        args.push("--yes".into());
    }
    if o.idle_only {
        args.push("--idle-only".into());
    }
    args.extend(tok_args);
    let code = ssh_sudo(host, &args)?;
    drop(file);
    if code == 0
        && let Some(Target::Repo { owner, repo }) = &target
    {
        release_runs_on(owner, repo);
    }
    Ok(code)
}

/// After a runner is removed: while CI_RUNS_ON still points at the lab, the repository's jobs wait
/// for a lab runner that no longer exists (GitHub keeps them queued for up to 24 hours). If no
/// self-hosted runner is left on the repository, delete the variable so its jobs go back to
/// GitHub-hosted runners; otherwise keep it and say why.
pub fn release_runs_on(owner: &str, repo: &str) {
    let full = format!("{owner}/{repo}");
    let left = Captured::gh(&[
        "api",
        &format!("repos/{full}/actions/runners"),
        "--jq",
        ".total_count",
    ])
    .output();
    let manual = format!("gh variable delete CI_RUNS_ON --repo {full}");
    let n = match left {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u64>()
            .ok(),
        _ => None,
    };
    match n {
        Some(0) => {
            said(
                Said::Aside,
                &format!("{full}: {}", crate::keep_private::BEFORE_PUBLIC),
            );
            let del = Captured::gh(&["variable", "delete", "CI_RUNS_ON", "--repo", &full]).output();
            match del {
                Ok(o) if o.status.success() => said(
                    Said::Ok,
                    &format!(
                        "no self-hosted runner is left on {full}; deleted its variable CI_RUNS_ON, so its jobs go to GitHub-hosted runners again"
                    ),
                ),
                Ok(o) if String::from_utf8_lossy(&o.stderr).contains("not found") => said(
                    Said::Ok,
                    &format!(
                        "{full} has no variable CI_RUNS_ON; its jobs already go to GitHub-hosted runners"
                    ),
                ),
                _ => said(
                    Said::Warn,
                    &format!(
                        "could not delete the variable CI_RUNS_ON of {full}; until it is gone, its jobs wait for a lab runner. Run: {manual}"
                    ),
                ),
            }
        }
        Some(k) => said(
            Said::Aside,
            &format!(
                "{full} still has {k} self-hosted runner(s), so its variable CI_RUNS_ON is kept"
            ),
        ),
        None => said(
            Said::Warn,
            &format!(
                "could not ask GitHub whether {full} has other runners. If none is left, its jobs wait for a lab runner until you run: {manual}"
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The last line `verdict` says for `code`.
    fn last_line(code: i32) -> String {
        let mut buf: Vec<u8> = vec![];
        {
            let mut rp = crate::report::Report::new(
                crate::report::Form::Human { verbose: false },
                crate::ui::Style {
                    color: false,
                    unicode: true,
                },
                0,
                Box::new(&mut buf),
            );
            verdict(&mut rp, "host-a", code);
        }
        String::from_utf8(buf).unwrap().trim().to_string()
    }

    #[test]
    fn the_last_line_says_what_was_done_and_what_was_not() {
        assert_eq!(
            last_line(0),
            "✓ host-a is ready: updated, and doctor found no problem"
        );
        assert!(last_line(UPDATE_FAILED).contains("doctor was not run"));
        assert!(
            last_line(DOCTOR_FAILED)
                .starts_with("✗ host-a was updated, but doctor reported a problem")
        );
        // sudo timed out, or the connection went: nothing is claimed about the host
        let v = last_line(1);
        assert!(
            v.contains("no result from host-a (sudo or ssh ended with exit 1)")
                && v.ends_with("runyard sync --host host-a --watch"),
            "{v}"
        );
    }

    #[test]
    fn the_update_and_doctor_ask_for_sudo_once() {
        let c = update_command(" --utf8 --drain-timeout 600", None);
        assert_eq!(c.matches("sudo").count(), 1, "{c}");
        assert!(c.starts_with("sudo sh -c \"bash "), "{c}");
        // the login user's $HOME, expanded before sudo (inside double quotes), kept as one word
        assert!(c.contains("--prebuilt '$HOME/.runyard-incoming' --utf8 --drain-timeout 600 || exit 90; echo; runyard doctor || exit 91\""), "{c}");
        // sync: the rest of the sync in place of doctor, under the same sudo
        let c = update_command("", Some("runyard host sync-start /tmp/x --no-follow"));
        assert_eq!(c.matches("sudo").count(), 1, "{c}");
        assert!(
            c.ends_with("|| exit 90; runyard host sync-start /tmp/x --no-follow\""),
            "{c}"
        );
    }

    #[test]
    fn a_release_and_a_development_build_put_the_checkout_at_their_commit() {
        use crate::builds::Build;
        let s = fetch_script(
            "https://example.com/runyard",
            Some(&Build::Release("v1.2.3".into())),
        );
        assert!(s.contains(r#"checkout -q -f --detach "refs/tags/v1.2.3""#));
        assert!(s.contains("fetch -q --prune --tags origin"));
        assert!(!s.contains("pull -q"));
        let c = "0123456789abcdef0123456789abcdef01234567";
        let s = fetch_script("https://example.com/runyard", Some(&Build::Dev(c.into())));
        assert!(s.contains(&format!("checkout -q -f --detach {c}")));
        assert!(!s.contains("pull -q") && !s.contains("refs/tags/"));
        let s = fetch_script("https://example.com/runyard", None);
        assert!(s.contains("symbolic-ref -q HEAD"));
        assert!(s.contains("pull -q --ff-only --prune"));
        assert!(!s.contains("refs/tags/"));
    }

    #[test]
    fn fetch_script_undoes_sparse_checkout() {
        let s = fetch_script("git@github.com:example/runyard.git", None);
        assert!(s.contains("sparse-checkout disable"));
        assert!(s.contains("pull -q --ff-only"));
        assert!(s.contains("RUNYARD-STATE"));
    }

    #[test]
    fn fetch_script_switches_a_checkout_of_another_origin_without_sudo() {
        let s = fetch_script("https://example.com/new/runyard", None);
        assert!(s.contains(r#"if [ "$was" != https://example.com/new/runyard ]; then"#));
        let switch: String = s
            .lines()
            .skip_while(|l| !l.contains("[ \"$was\" !="))
            .take_while(|l| !l.starts_with("fi"))
            .collect();
        assert!(switch.contains("set-url origin"), "{switch}");
        assert!(!switch.contains("sudo"), "{switch}");
        assert!(!s.contains("rm -rf"));
    }

    /// The script against local repositories: the host part that needs GitHub, sudo and
    /// /opt is replaced. Moving to another origin (with unrelated history, as runyard's move to
    /// its public repository) switches the checkout in place and keeps the old commit; the next
    /// run only pulls.
    #[test]
    fn fetch_script_switches_origin_on_disk() {
        use std::process::Command;
        let t = std::env::temp_dir().join(format!("runyard-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let _ = std::fs::create_dir_all(&t);
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&t)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        for r in ["old", "new"] {
            assert!(git(&["init", "-q", r]));
            assert!(git(&[
                "-C",
                r,
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                r,
            ]));
        }
        let (old, new, src) = (t.join("old"), t.join("new"), t.join("src"));
        assert!(git(&["clone", "-q", &old.to_string_lossy(), "src"]));
        let script: String = fetch_script(&new.to_string_lossy(), None)
            .lines()
            .skip_while(|l| !l.starts_with("if [ -d"))
            .map(|l| l.replace("sudo ", "") + "\n")
            .collect();
        let script = format!("set -eu\nd={}\n{script}", src.display());
        let run = || {
            Command::new("bash")
                .args(["-c", &script])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        };
        let first = run();
        assert!(
            first.contains("the old commit is kept as branch before-"),
            "{first}"
        );
        assert!(first.contains("RUNYARD-FETCH already at"), "{first}");
        let log = Command::new("git")
            .args(["-C", &src.to_string_lossy(), "log", "-1", "--format=%s"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        assert_eq!(log, "new");
        let branches = Command::new("git")
            .args([
                "-C",
                &src.to_string_lossy(),
                "branch",
                "--format=%(refname:short) %(subject)",
            ])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        assert!(
            branches
                .lines()
                .any(|l| l.starts_with("before-") && l.ends_with(" old")),
            "the old commit was not kept: {branches}"
        );
        let second = run();
        assert!(
            second.contains("RUNYARD-FETCH already at") && !second.contains("switched"),
            "{second}"
        );
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("o/r"), "o/r");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(remote_cmd(&["sudo".into(), "x;y".into()]), "sudo 'x;y'");
    }
}
