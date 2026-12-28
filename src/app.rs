//! The command line: arguments and what each command runs.

use crate::{
    cli::admin, cli::doctor, cli::remote, cli::scratch, cli::status, cli::status_list, cli::sync,
    cli::token, cli::update, config, host, sys, target,
};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "runyard",
    version = env!("RUNYARD_VERSION_LONG"),
    about = "Run a yard of self-hosted GitHub Actions runners on your own Linux machines",
    after_help = "Run on the runner host with sudo, or from your own machine with --host <name>, in\n\
                  any position (runyard status --host node-alpha). Tokens then come from gh on your\n\
                  machine and nothing is left on the host.\n\n\
                  Exit codes: 0 done; 1 found wrong (doctor, status, sync); 2 could not run; 3 not now\n\
                  (a busy runner, or a change a person makes first)."
)]
struct Cli {
    /// Act on this runner host over SSH (as `ssh NAME` reaches it) instead of this machine; with
    /// sync, on this host of the declaration only.
    #[arg(long, global = true, value_name = "NAME")]
    host: Option<String>,
    /// Treat this directory as / (for tests; status and doctor only).
    #[arg(long, global = true, hide = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Make the hosts match your declaration file (~/.config/runyard/runyard.toml, kept in a private
    /// repository of its own), runyard's own version included: shows the plan, asks once (y/N), then makes the changes as a job on
    /// each host that goes on to its end when you close the terminal. With --host: that host only.
    Sync(SyncArgs),
    /// Prepare a freshly installed Ubuntu host from your machine (--host): SSH key, runyard's
    /// source, the host bootstrap, doctor.
    Init(InitArgs),
    /// Install the latest release of runyard (or --dev, --release) on this machine, after checking
    /// it. The hosts run the build your declaration names: runyard sync.
    Update(UpdateArgs),
    /// Used by sync: register runners for a repository on the host and start them (one per
    /// seat). A repository gets runners from the declaration: runyard.toml, then runyard sync.
    /// `add --reregister` registers a runner again after GitHub deleted its registration.
    #[command(hide = true)]
    Add(AddArgs),
    /// Unregister runners (a repository's, or one runner) and stop them; --purge also deletes
    /// their users and files.
    Remove(RemoveArgs),
    /// Start runners (all if none are named) and check that they stay up.
    Start(StartArgs),
    /// Show the host's runners, what they do, and their recent jobs.
    Status(StatusArgs),
    /// Check the host: OS, hooks, disk, memory, temperature, network, time, updates, services.
    Doctor(DoctorArgs),
    /// Show or change the host's settings (/etc/runyard/runyard.conf); nothing is restarted.
    Config(ConfigArgs),
    /// Run OS maintenance now: apt full-upgrade with the runners drained, and a reboot if an update
    /// requires one (runyard-os-update.timer does the same every night; see config).
    OsUpdate(OsUpdateArgs),
    /// Read tokens with which the host sees which jobs are queued, so that its seats go to the
    /// repositories with work waiting (one per owner; read access to Actions only).
    Token(TokenArgs),
    /// Open a throwaway shell (or run a command) whose HOME, caches and temp files are deleted on exit.
    Scratch(ScratchArgs),
    /// Entry points of the job hooks (run by the runner as the instance user).
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        what: HookCmd,
    },
    /// What runs on the host itself (bootstrap, update, drain, timers); used by the units and
    /// host/run-update.sh.
    #[command(hide = true)]
    Host {
        #[command(subcommand)]
        what: HostCmd,
    },
}

#[derive(Args)]
struct SyncArgs {
    /// The declaration (default: $RUNYARD_FILE, else ~/.config/runyard/runyard.toml).
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// Removed: sync asks after the plan (y/N); --yes makes the changes without asking.
    #[arg(long, hide = true)]
    apply: bool,
    /// Make the changes without asking.
    #[arg(long, short = 'y', conflicts_with_all = ["watch", "cancel"])]
    yes: bool,
    /// Show the sync that is running on the hosts (or how the last one ended).
    #[arg(long, conflicts_with = "cancel")]
    watch: bool,
    /// Renamed: --watch.
    #[arg(long, hide = true)]
    follow: bool,
    /// Stop the sync that is running on the hosts, after the step it is in.
    #[arg(long)]
    cancel: bool,
    /// Removed: sync itself installs the build of runyard the declaration names.
    #[arg(long, hide = true)]
    now: bool,
    /// How long a host waits for a runner's job before it gives up its removal (until the next
    /// sync): 90, 90s, 30m, 6h, 1h30m.
    #[arg(long = "job-wait", alias = "wait-timeout", value_name = "DURATION", default_value = "6h", value_parser = duration)]
    wait_timeout: u64,
    /// Do not fetch the configuration repository first. Sync still stops if the checkout is
    /// behind what was fetched before, has changes that are not committed, or is on another
    /// branch than origin's default.
    #[arg(long)]
    no_fetch: bool,
    /// Change the hosts even though this runyard was built locally (cargo install, cargo build)
    /// and not published by the release or development build workflow.
    #[arg(long)]
    allow_local_build: bool,
    /// Do not ask rdap.org who holds an address that jobs reach past a host's router (the
    /// address is sent there). Without it, no line to declare is suggested. Also: RUNYARD_NO_RDAP=1.
    #[arg(long)]
    no_rdap: bool,
    /// Show the details: each setting with its default and where it is declared, each
    /// repository, each check of a build.
    #[arg(long, short = 'v')]
    verbose: bool,
}

/// A duration in seconds from 90, 90s, 30m, 6h or 1h30m (a bare number is seconds, as the
/// --drain-timeout and --wait-timeout of before 0.13 took).
fn duration(s: &str) -> Result<u64, String> {
    let bad = || format!("'{s}' is not a duration (examples: 90, 90s, 30m, 6h, 1h30m)");
    let t = s.trim();
    if t.is_empty() {
        return Err(bad());
    }
    if let Ok(n) = t.parse::<u64>() {
        return Ok(n);
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    let mut last_unit = u64::MAX;
    for c in t.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return Err(bad()),
        };
        // units from large to small, each once, each after a number
        if num.is_empty() || unit >= last_unit {
            return Err(bad());
        }
        let n: u64 = num.parse().map_err(|_| bad())?;
        total = n
            .checked_mul(unit)
            .and_then(|x| total.checked_add(x))
            .ok_or_else(bad)?;
        num.clear();
        last_unit = unit;
    }
    if !num.is_empty() {
        return Err(bad());
    }
    Ok(total)
}

#[derive(Args)]
struct OsUpdateArgs {
    /// How long to wait for running jobs before giving up (nothing is upgraded then): 90, 90s,
    /// 30m, 1h.
    #[arg(long = "job-wait", alias = "drain-timeout", value_name = "DURATION", default_value = "1h", value_parser = duration)]
    drain_timeout: u64,
}

#[derive(Subcommand)]
enum HookCmd {
    JobStarted,
    JobCompleted,
    /// Tests: does this runner hold a seat (as job-started checks it)?
    SeatTest,
}

#[derive(Subcommand)]
enum HostCmd {
    /// Install or upgrade this host: packages, the release, units, then start the runners.
    Bootstrap {
        #[arg(long, short)]
        verbose: bool,
        #[arg(long)]
        force: bool,
        #[arg(long, default_value_t = 3600)]
        drain_timeout: u64,
    },
    /// Run the bootstrap as the unit runyard-update and show its output.
    Update {
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        cancel: bool,
        /// Start the update and return (the host's own `follow`): its output is in
        /// /var/log/runyard/update.out.
        #[arg(long, conflicts_with_all = ["follow", "cancel"])]
        detach: bool,
        /// Run the bootstrap of this program (the new version) under this one, which checks the
        /// host after the switch and goes back if it does not work (the host's own follow).
        #[arg(long, requires = "token", conflicts_with_all = ["follow", "cancel"])]
        supervise: Option<String>,
        #[arg(long, requires = "supervise")]
        token: Option<String>,
        #[arg(long)]
        color: bool,
        #[arg(long)]
        utf8: bool,
        /// Options for the bootstrap (--verbose, --force, --drain-timeout N).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a command with its output appended to a file.
    RunLogged {
        out: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// Stop the runners, each once its job has ended.
    Drain {
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
        #[arg(long)]
        force: bool,
    },
    /// Start the runners a drain stopped.
    Restore,
    /// runyard-wreck.timer: start runners an interrupted update or a dead runyard-master left
    /// stopped. Also run as runyard-wreck.
    Wreck,
    /// Back to the previous release with the runners drained.
    Rollback {
        #[arg(long = "job-wait", alias = "drain-timeout", default_value = "1h", value_parser = duration)]
        drain_timeout: u64,
    },
    /// runyard-master.service: give the seats to the runners, check the job network, share
    /// memory. Also run as runyard-master.
    Master {
        #[arg(long)]
        once: bool,
    },
    /// runyard-scout.service: ask GitHub for queued jobs and try what jobs may reach, for
    /// runyard-master. The only host process that reads the read tokens. Also run as
    /// runyard-scout.
    Scout {
        #[arg(long)]
        once: bool,
    },
    /// The repositories whose jobs warn that their README lacks the keep-private badge (sync
    /// sets them): print them, or --set a comma-separated list.
    Unbadged {
        #[arg(long, value_name = "OWNER/REPO,...")]
        set: Option<String>,
    },
    /// runyard-observe.service: look at the runner units, the CPU, memory and disk left, for
    /// runyard-master; keep what each job did. Also run as runyard-observe.
    Observe {
        #[arg(long)]
        once: bool,
    },
    /// Set the clock from GitHub when it is wrong (runyard-clock.timer).
    Clock,
    /// Trim old runner logs and the apt cache (runyard-cleanup.timer).
    Cleanup {
        /// Only at this host's start in its maintenance window, once a day (the timer asks
        /// every 15 minutes); without it, now.
        #[arg(long = "when-due")]
        when_due: bool,
    },
    /// OS maintenance in the window (runyard-os-update.timer).
    OsUpdate {
        #[arg(long)]
        scheduled: bool,
        #[arg(long = "job-wait", alias = "drain-timeout", value_parser = duration)]
        drain_timeout: Option<u64>,
    },
    /// The installed releases of runyard: stage, switch, roll back, prune.
    Release {
        #[command(subcommand)]
        what: ReleaseCmd,
    },
    /// A runner's systemd unit.
    Unit {
        /// of, install or uninstall
        action: String,
        instance: String,
    },
    /// sync: take the job file (and its token files) and run it as runyard-sync.service.
    SyncStart {
        file: PathBuf,
        #[arg(long)]
        no_follow: bool,
        /// A build of runyard (vX.Y.Z or dev@<commit>) for the job to install first, from
        /// --from; this returns at once and the steps run with it.
        #[arg(long, requires = "from")]
        install: Option<String>,
        /// The directory the build was delivered to (absolute).
        #[arg(long, requires = "install")]
        from: Option<String>,
        /// The build may be older than what runs.
        #[arg(long, requires = "install")]
        allow_older: bool,
    },
    /// The names runyard derives for runner N of a repository (or organization): key, unit,
    /// slice, user and the name on GitHub.
    Names {
        target: String,
        n: u32,
        #[arg(long)]
        org: bool,
    },
    /// A runner unit's ExecCondition: take a seat if one is free for the unit, else
    /// leave it on standby (exit 1: systemd skips the start).
    SeatCheck { unit: String },
    /// The unit of sync-start.
    SyncRun { file: PathBuf },
    /// Show the running sync, or how the last one ended.
    SyncFollow {
        /// Its events as they are (JSON lines), for the machine that runs sync to lay out.
        #[arg(long)]
        events: bool,
    },
    /// runyard-update.service when the host updates itself (follow): run as a copy of the
    /// version in use, it runs the new program's bootstrap, checks the host after the switch, and
    /// goes back to the previous release if it does not work.
    Supervise {
        #[arg(long)]
        new: String,
        /// The build, as follow records it (vX.Y.Z or dev@<commit>).
        #[arg(long)]
        token: String,
        /// Options for the bootstrap.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// What an update from the release in use (or --from VERSION) to this program changes by
    /// itself, and what a person has to change first. Exit 0: it may go on; 3: change first.
    CheckUpgrade {
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Install a build of runyard on this host: from GitHub (the newest of its channel, or the
    /// one named) or from a directory your machine delivered it to; checked, then switched with
    /// the runners drained and the version in use watching the new one.
    Install {
        /// vX.Y.Z or dev@<commit> (default: the newest build of the host's channel).
        build: Option<String>,
        /// Take the build from this directory instead of GitHub.
        #[arg(long)]
        from: Option<PathBuf>,
        /// Install it even when it is older than what runs.
        #[arg(long)]
        allow_older: bool,
        /// How long the update waits for running jobs, in seconds.
        #[arg(long)]
        job_wait: Option<u64>,
        /// Run as the unit runyard-install and show its output.
        #[arg(long)]
        detach: bool,
        /// With --detach: say it as events (JSON lines), for the machine that runs sync to lay
        /// out: its output, then how the install ended.
        #[arg(long, requires = "detach")]
        events: bool,
    },
    /// Stop the running sync after its current step.
    SyncCancel,
    /// As the runner user: download actions/runner and register it.
    InstallRunner {
        #[arg(long)]
        url: String,
        #[arg(long)]
        labels: Option<String>,
        #[arg(long)]
        name: Option<String>,
        /// Register with --disableupdate from this actions/runner version (runyard keeps it).
        #[arg(long, requires = "sha256")]
        version: Option<String>,
        #[arg(long, requires = "version")]
        sha256: Option<String>,
    },
    /// As the runner user: move the files of another actions/runner version in (the version's
    /// tarball in /opt/runyard/dist, checked), or with --back the files before the last swap.
    SwapRunner {
        #[arg(long, required_unless_present = "back", requires = "sha256")]
        version: Option<String>,
        #[arg(long, requires = "version")]
        sha256: Option<String>,
        #[arg(long, conflicts_with = "version")]
        back: bool,
    },
    /// Write what jobs may reach on the network, try it out, and record the result (runners go
    /// online only after a check passed).
    NetworkCheck {
        /// Only when due (runyard-probe.timer): after boot, 10 minutes after a check that
        /// passed, at once after one that failed; not during an update or OS maintenance.
        #[arg(long)]
        when_due: bool,
    },
    /// End the job a runner runs now, all of its processes, and keep the runner online (a
    /// runner unit of 0.18; the job is reported as failed on GitHub).
    StopJob { unit: String },
    /// runyard-netns@.service: make (up) or remove (down) the network namespace of a runner
    /// (setting job-network = isolated).
    Netns {
        #[arg(value_parser = ["up", "down"])]
        action: String,
        key: String,
    },
    /// The runner unit's ExecStartPre (as root): put the runner KEY back to a clean state, its
    /// user's stray processes killed, before it starts.
    ResetRunner { key: String },
    /// In a unit with the access lists: A must be refused, B reachable.
    NetProbe {
        #[arg(long)]
        denied: Vec<std::net::IpAddr>,
        #[arg(long)]
        allowed: Vec<std::net::IpAddr>,
        /// HOST:PORT that a TCP connection must reach (the way out, job-network isolated).
        #[arg(long)]
        connect: Vec<String>,
    },
    /// runyard-runner-update.timer: install a new actions/runner on idle runners that start
    /// directly (a canary first).
    RunnerUpdate {
        /// GitHub's answer for the latest release, from a file (tests).
        #[arg(long)]
        release: Option<PathBuf>,
    },
    /// Check free disk space and the network before an update changes anything.
    Preflight {
        #[arg(long)]
        disk: Vec<String>,
        #[arg(long)]
        network: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ReleaseCmd {
    Stage { commit: String },
    Switch { id: String },
    Rollback,
    Prune,
    Current,
    Previous,
}

#[derive(Args)]
struct TokenArgs {
    #[command(subcommand)]
    what: TokenCmd,
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Store the read token of a user or organization (asked for without echo) and check it
    /// against the repositories of that owner on the host.
    Set {
        owner: String,
        /// Read the token from this private file and delete it (used by --host).
        #[arg(long, value_name = "FILE", hide = true)]
        token_file: Option<PathBuf>,
    },
    /// Delete an owner's read token (its runners' seats then go by turns).
    Remove { owner: String },
    /// The owners with runners on the host, their tokens, and whether GitHub accepts them.
    List,
}

#[derive(Args)]
struct ConfigArgs {
    #[command(subcommand)]
    what: ConfigCmd,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Every setting with its value (and whether it is the default).
    List,
    /// The value of one setting.
    Get { key: String },
    /// Change one setting, e.g. `config set max-concurrent-jobs 3` (needs sudo on the host).
    Set { key: String, value: String },
}

#[derive(Args)]
struct HostRunArgs {
    /// Git URL of runyard's source, cloned on the host (default: runyard's repository on GitHub).
    /// An SSH URL uses your forwarded ssh-agent.
    #[arg(long)]
    repo_url: Option<String>,
    /// Show the full output of every bootstrap step instead of one line per step.
    #[arg(long, short)]
    verbose: bool,
    /// Stop busy runners without waiting for their jobs (the running jobs are cancelled).
    #[arg(long)]
    force: bool,
    /// How long to wait for running jobs before giving up (nothing is forced on timeout): 90,
    /// 90s, 30m, 1h.
    #[arg(long = "job-wait", alias = "drain-timeout", value_name = "DURATION", default_value = "1h", value_parser = duration)]
    drain_timeout: u64,
}

#[derive(Args)]
struct InitArgs {
    #[command(flatten)]
    run: HostRunArgs,
}

#[derive(Args)]
struct UpdateArgs {
    /// Install this release instead of the latest, also an older one: X.Y.Z (0.21.1).
    #[arg(long, value_name = "X.Y.Z", conflicts_with = "dev")]
    release: Option<String>,
    /// Install the newest development build of the default branch (built and checked like a
    /// release after each successful CI of main) instead of the latest release. Only the newest
    /// is kept: COMMIT (its first 12 digits or more) makes sure it is that one. Without --dev,
    /// `runyard update` goes back to the latest release.
    #[arg(long, value_name = "COMMIT", num_args = 0..=1, default_missing_value = "")]
    dev: Option<String>,
    /// Show each check of the build (its archive's SHA-256, its build provenance).
    #[arg(long, short = 'v')]
    verbose: bool,
    /// Removed: the hosts are updated by runyard sync.
    #[arg(long, hide = true)]
    all: bool,
    #[arg(long, hide = true)]
    no_sync: bool,
    #[arg(long, hide = true)]
    full: bool,
    #[arg(long, hide = true)]
    follow: bool,
    #[arg(long, hide = true)]
    cancel: bool,
}

/// What `update --host`, `update --all` and `sync --now` say since 0.21 (for one release).
const HOSTS_BY_SYNC: &str = "runyard update installs runyard on this machine only. A host runs the build your declaration names (channel = \"release\" or \"dev\", or version = \"X.Y.Z\" in [hosts.<name>]), and runyard sync installs it: runyard sync (--watch shows it, --cancel stops it)";

#[derive(Args)]
struct StartArgs {
    /// Repositories (<owner>/<repo>) or runner names; all if omitted.
    #[arg(value_name = "REPOSITORY|RUNNER")]
    instances: Vec<String>,
}

#[derive(Args)]
struct ScratchArgs {
    /// Keep the directory after exit (it is removed by your next scratch session).
    #[arg(long)]
    keep: bool,
    /// Where to create the directory (disk-backed by default; /tmp may be RAM).
    #[arg(long, default_value = "/var/tmp")]
    dir: PathBuf,
    /// Command to run instead of a shell, after `--` (for example: -- julia --project -e 'using Pkg').
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct AddArgs {
    /// <owner>/<repo> (or an organization with --org).
    target: String,
    /// Register to an organization instead of a repository.
    #[arg(long)]
    org: bool,
    /// Ignored since 0.10 (runners are named after their repository); kept so that older
    /// declaration files and scripts still work.
    #[arg(long, hide = true)]
    instance: Option<String>,
    /// Extra runner labels, comma-separated (the host's labels, default "runyard", come first; none names the host). Default: none.
    #[arg(long)]
    labels: Option<String>,
    /// Register again even if the runner is already registered to this repository (after GitHub
    /// deleted the registration). Removes the local registration first; the user and files are kept.
    #[arg(long)]
    reregister: bool,
    /// Used by sync: register this runner (#N) again, as --reregister does, when GitHub no longer
    /// has its registration. May be given more than once. Shown in --help: sync looks for it
    /// there to tell whether the host can do this.
    #[arg(long, value_name = "N")]
    reregister_member: Vec<u32>,
    /// With --host: also set the repository variable CI_RUNS_ON so its jobs go to these runners.
    #[arg(long)]
    set_runs_on: bool,
    /// Removed in 0.21: runyard never registers a runner to a public repository (anyone can open
    /// a pull request from a fork, and its jobs would run on the host). Said so, and refused.
    #[arg(long, hide = true)]
    allow_public: bool,
    /// Read the registration token from this private file and delete it (used by --host).
    #[arg(long, value_name = "FILE", hide = true)]
    token_file: Option<PathBuf>,
    /// Read the removal token for scaling down from this private file and delete it (used by --host).
    #[arg(long, value_name = "FILE", hide = true)]
    removal_token_file: Option<PathBuf>,
    /// Used by sync, which sets CI_RUNS_ON itself.
    #[arg(long, hide = true)]
    from_sync: bool,
    /// Used by sync: how many runners (#1 ... #N), the host's seats (max-concurrent-jobs), so
    /// that sync's plan and the host agree. Before 0.21 a setting of its own; it is refused
    /// without --from-sync (a repository always gets as many runners as the host has seats).
    #[arg(long, value_name = "N")]
    count: Option<u32>,
    /// Ignored (before 0.7.0: the directory of the host scripts).
    #[arg(long, hide = true)]
    scripts: Option<PathBuf>,
}

#[derive(Args)]
struct StatusArgs {
    /// Every host of your declaration, one line each: ok, a pending reboot, a problem, out of
    /// reach, or not known. Asks no password.
    #[arg(long, conflicts_with_all = ["host", "json", "jobs", "verbose", "events", "summary"])]
    all: bool,
    /// This host in short as one line of JSON, for status --all; needs no root.
    #[arg(long, hide = true, conflicts_with_all = ["json", "jobs", "verbose", "events"])]
    summary: bool,
    /// Print JSON instead of a table.
    #[arg(long)]
    json: bool,
    /// Also list the last N jobs of each runner.
    #[arg(long, default_value_t = 0, value_name = "N")]
    jobs: usize,
    /// One line per runner instead of one per repository.
    #[arg(long, short)]
    verbose: bool,
    /// What it shows as JSON lines, for the machine that runs status over SSH to lay out.
    #[arg(long, hide = true, conflicts_with = "json")]
    events: bool,
}

#[derive(Args)]
struct DoctorArgs {
    /// Print JSON instead of the checks laid out: {"schema": 1, "host", "checks": [{"level",
    /// "name", "detail"}], "counts"}.
    #[arg(long, conflicts_with_all = ["plain", "verbose"])]
    json: bool,
    /// One line per check: what runyard-update reads after an update (also of older versions).
    #[arg(long, hide = true)]
    plain: bool,
    /// Show every check, also the ones folded into one line per runner.
    #[arg(long, short)]
    verbose: bool,
    /// Skip the network checks.
    #[arg(long)]
    offline: bool,
    /// The checks as JSON lines, for the machine that runs doctor over SSH to lay out.
    #[arg(long, hide = true, conflicts_with_all = ["plain", "json"])]
    events: bool,
    /// The Ubuntu release runyard supports.
    #[arg(long, default_value = "26.04", hide = true)]
    expected_os: String,
}

#[derive(Args)]
struct RemoveArgs {
    /// <owner>/<repo> (every runner of it on the host), or one runner's name (status --verbose).
    #[arg(value_name = "REPOSITORY|RUNNER")]
    instance: String,
    /// Also delete the runner's user and all its files.
    #[arg(long)]
    purge: bool,
    /// Do not ask for confirmation.
    #[arg(long, short = 'y')]
    yes: bool,
    /// Keep runners that are running a job instead of cancelling the job (exit code 3 when one
    /// was kept; run the command again later).
    #[arg(long)]
    idle_only: bool,
    /// Used by sync: forget the registration here without contacting GitHub; sync deletes it on
    /// GitHub later with gh on your machine.
    #[arg(long, hide = true)]
    unregister_later: bool,
    /// With --host: the repository the runner is registered to, if the host has no record of it.
    #[arg(long, value_name = "OWNER/REPO")]
    repo: Option<String>,
    /// Read the removal token from this private file and delete it (used by --host).
    #[arg(long, value_name = "FILE", hide = true)]
    token_file: Option<PathBuf>,
    /// Ignored (before 0.7.0: the directory of the host scripts).
    #[arg(long, hide = true)]
    scripts: Option<PathBuf>,
}

/// The program (both names, runyard and runyard): parse the arguments and run.
pub fn main() -> ! {
    let cli = Cli::parse_from(entry_args(std::env::args_os().collect()));
    let code = match run(cli) {
        Ok(c) => c,
        Err(e) => {
            crate::out::error(&format!("runyard: error: {e}"));
            2
        }
    };
    std::process::exit(code);
}

/// The names the program runs under on a host (links to bin/runyard in each release), so that
/// ps, top and the journal tell its roles apart. Each name stands for the arguments it puts first.
pub const ROLES: &[(&str, &[&str])] = &[
    ("runyard-master", &["host", "master"]),
    ("runyard-scout", &["host", "scout"]),
    ("runyard-observe", &["host", "observe"]),
    ("runyard-probe", &["host", "network-check"]),
    ("runyard-wreck", &["host", "wreck"]),
    ("runyard-clerk", &["hook"]),
];

/// The arguments as runyard reads them: run as one of ROLES, the role's arguments come first.
fn entry_args(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let name = args
        .first()
        .and_then(|a| std::path::Path::new(a).file_name())
        .map(|n| n.to_string_lossy().into_owned());
    if let Some((_, first)) = ROLES.iter().find(|(r, _)| Some(*r) == name.as_deref()) {
        let rest = args.split_off(1.min(args.len()));
        args = std::iter::once("runyard".into())
            .chain(first.iter().map(|a| (*a).into()))
            .chain(rest)
            .collect();
    }
    args
}

fn run(cli: Cli) -> Result<i32, String> {
    if let Cmd::Hook { what } = cli.cmd {
        return Ok(run_hook(what));
    }
    if let Cmd::Host { what } = cli.cmd {
        return run_host(what);
    }
    if let Cmd::Sync(a) = &cli.cmd
        && a.now
    {
        return Err(format!("--now was removed in 0.21. {HOSTS_BY_SYNC}"));
    }
    if let Cmd::Sync(a) = &cli.cmd
        && a.apply
    {
        return Err("--apply was removed in 0.22: runyard sync shows the plan and asks (y/N); runyard sync --yes makes the changes without asking".into());
    }
    if let Cmd::Sync(a) = &cli.cmd
        && a.follow
    {
        return Err("sync --follow is now sync --watch (0.22)".into());
    }
    if let Cmd::Update(u) = &cli.cmd
        && (cli.host.is_some() || u.all || u.no_sync || u.full || u.follow || u.cancel)
    {
        return Err(HOSTS_BY_SYNC.into());
    }
    if let Cmd::Sync(a) = cli.cmd {
        return sync::run(&sync::Opts {
            file: a.file,
            only_host: cli.host,
            yes: a.yes,
            watch: a.watch,
            cancel: a.cancel,
            wait_timeout: a.wait_timeout,
            no_fetch: a.no_fetch,
            allow_local_build: a.allow_local_build,
            no_rdap: a.no_rdap,
            verbose: a.verbose,
        });
    }
    if let Cmd::Status(s) = &cli.cmd
        && s.all
    {
        return status_list::run();
    }
    if let Cmd::Add(a) = &cli.cmd
        && let Some(n) = a.count
        && !a.from_sync
    {
        return Err(format!(
            "--count {n}: since 0.21 a repository gets as many runners as the host has seats; \
             change the seats instead (max-concurrent-jobs in your declaration, then runyard sync)"
        ));
    }
    if let Cmd::Add(a) = &cli.cmd
        && !a.from_sync
        && !a.reregister
        && !a.allow_public
    {
        return Err(ADD_BY_SYNC.into());
    }
    if let Some(h) = &cli.host {
        if h.starts_with('-') || h.is_empty() {
            return Err(format!("invalid --host '{h}'"));
        }
        return run_remote(h, cli.cmd);
    }
    if let Cmd::Init(_) = cli.cmd {
        return Err("init runs from your own machine: runyard init --host <name> (on the host itself, run sudo ./host/bootstrap.sh)".into());
    }
    if let Cmd::Update(u) = cli.cmd {
        return update_here(u);
    }
    if !cfg!(target_os = "linux") {
        return Err(match cli.cmd {
            Cmd::Scratch(_) => {
                "scratch runs where you are; log in to the host and run `runyard scratch` there"
                    .into()
            }
            _ => {
                "this command acts on a runner host (Linux); from this machine, add --host <name> \
                  to it (for example: runyard status --host host-a), or see every host: runyard status --all"
                    .into()
            }
        });
    }
    let host = sys::Host::new(cli.root);
    match cli.cmd {
        Cmd::Add(a) if a.allow_public => Err(ALLOW_PUBLIC_GONE.into()),
        Cmd::Add(a) => admin::add(
            &host,
            &admin::AddOpts {
                target: target::Target::parse(&a.target, a.org)?,
                instance: a.instance,
                labels: a.labels,
                token_file: a.token_file,
                removal_token_file: a.removal_token_file,
                count: a.count,
                reregister: a.reregister,
                reregister_members: a.reregister_member,
                from_sync: a.from_sync,
            },
        ),
        Cmd::Status(s) if s.summary => status::run_summary(&host),
        Cmd::Status(s) => status::run(
            &host,
            &status::Options {
                json: s.json,
                events: s.events,
                jobs: s.jobs,
                verbose: s.verbose,
            },
        ),
        Cmd::Init(_) | Cmd::Update(_) | Cmd::Sync(_) | Cmd::Hook { .. } | Cmd::Host { .. } => {
            Err("internal error: this command is dispatched before the host is opened".into())
        }
        Cmd::OsUpdate(a) => {
            if host.is_fake() {
                return Err("os-update cannot be used with --root".into());
            }
            Ok(host::update::osupdate::main(host::update::osupdate::Opts {
                scheduled: false,
                drain_timeout: Some(a.drain_timeout),
            }))
        }
        Cmd::Start(a) => admin::start(&host, &a.instances),
        Cmd::Token(t) => {
            if host.is_fake() {
                return Err("token cannot be used with --root".into());
            }
            match t.what {
                TokenCmd::Set { owner, token_file } => token::set(&owner, token_file.as_deref()),
                TokenCmd::Remove { owner } => token::remove(&owner),
                TokenCmd::List => token::list(),
            }
        }
        Cmd::Config(c) => match c.what {
            ConfigCmd::List => config::list(&host),
            ConfigCmd::Get { key } => config::get(&host, &key),
            ConfigCmd::Set { key, value } => config::set(&host, &key, &value),
        },
        Cmd::Scratch(s) => scratch::run(&scratch::Options {
            base: s.dir,
            keep: s.keep,
            command: s.command,
        }),
        Cmd::Doctor(d) => doctor::run(
            &host,
            &doctor::Options {
                plain: d.plain,
                json: d.json,
                verbose: d.verbose,
                events: d.events,
                offline: d.offline,
                expected_os: d.expected_os,
            },
        ),
        Cmd::Remove(r) => admin::remove(
            &host,
            &admin::RemoveOpts {
                instance: r.instance,
                purge: r.purge,
                yes: r.yes,
                token_file: r.token_file,
                idle_only: r.idle_only,
                unregister_later: r.unregister_later,
            },
        ),
    }
}

fn run_hook(what: HookCmd) -> i32 {
    match what {
        HookCmd::JobStarted => host::clerk::hooks::job_started(),
        HookCmd::JobCompleted => host::clerk::hooks::job_completed(),
        HookCmd::SeatTest => {
            if !host::testing() {
                crate::out::error("runyard: hook seat-test is for tests only");
                return 2;
            }
            let p = host::Paths::get();
            let conf = sys::Conf::parse(&std::fs::read_to_string(&p.conf).unwrap_or_default());
            let r = host::clerk::hooks::seat_held(&conf);
            match r {
                Ok(()) => 0,
                Err(e) => {
                    crate::out::error(&e);
                    1
                }
            }
        }
    }
}

fn run_host(what: HostCmd) -> Result<i32, String> {
    use host::{Out, Paths, Stdout, master::drain, update::release};
    if !host::testing() {
        // Host commands run as root: the programs they start are looked up in the system
        // directories only, whatever PATH the caller had.
        // SAFETY: still single-threaded here; no other thread reads the environment.
        unsafe { std::env::set_var("PATH", host::SAFE_PATH) };
    }
    let p = Paths::get();
    Ok(match what {
        HostCmd::Bootstrap {
            verbose,
            force,
            drain_timeout,
        } => host::update::bootstrap::main(host::update::bootstrap::Opts {
            verbose,
            force,
            drain_timeout,
        }),
        HostCmd::Update {
            follow,
            cancel,
            detach,
            supervise,
            token,
            color,
            utf8,
            args,
        } => host::update::run_update::main(host::update::run_update::Opts {
            follow,
            cancel,
            detach,
            supervise: supervise.zip(token),
            color,
            utf8,
            args,
        }),
        HostCmd::RunLogged { out, cmd } => host::update::run_update::run_logged(&out, &cmd),
        HostCmd::Drain { timeout, force } => {
            host::guard_signals();
            match drain::drain_all(&p, timeout, force, "", &mut Stdout) {
                Ok(()) => 0,
                Err(_) => 1,
            }
        }
        HostCmd::Restore => match drain::restore(&p, &mut Stdout) {
            Ok(()) => 0,
            Err(_) => 1,
        },
        HostCmd::Wreck => host::update::timers::wreck(),
        HostCmd::Master { once } => host::master::main(once),
        HostCmd::Scout { once } => host::scout::main(once),
        HostCmd::Observe { once } => host::observe::main(once),
        HostCmd::Unbadged { set } => {
            let conf = host::Paths::get().conf;
            match set {
                None => {
                    let all = crate::keep_private::read(&conf);
                    crate::out::data(&all.into_iter().collect::<Vec<_>>().join(" "));
                    0
                }
                Some(list) => {
                    let all = list
                        .split(',')
                        .map(|r| r.trim().to_ascii_lowercase())
                        .filter(|r| !r.is_empty())
                        .collect();
                    match crate::keep_private::write(&crate::keep_private::file(&conf), &all) {
                        Ok(()) => 0,
                        Err(e) => {
                            crate::out::error(&format!("runyard: {e}"));
                            1
                        }
                    }
                }
            }
        }
        HostCmd::Rollback { drain_timeout } => host::update::bootstrap::rollback(drain_timeout),
        HostCmd::Clock => host::update::timers::clock(),
        HostCmd::Cleanup { when_due } => host::update::timers::cleanup(when_due),
        HostCmd::OsUpdate {
            scheduled,
            drain_timeout,
        } => host::update::osupdate::main(host::update::osupdate::Opts {
            scheduled,
            drain_timeout,
        }),
        HostCmd::Release { what } => {
            let r = match what {
                ReleaseCmd::Stage { commit } => {
                    // Tests may stage another program (one that does not run, to see it refused).
                    let exe = match host::test_env("RUNYARD_TEST_STAGE_BIN") {
                        Some(b) => std::path::PathBuf::from(b),
                        None => std::env::current_exe().map_err(|e| e.to_string())?,
                    };
                    release::stage(&p, &exe, &commit).map(|id| crate::out::data(&id))
                }
                ReleaseCmd::Switch { id } => release::switch(&p, &id).map(|said| {
                    for l in said {
                        crate::host::say(&l);
                    }
                }),
                ReleaseCmd::Rollback => release::rollback(&p).map(|(id, said)| {
                    for l in said {
                        crate::host::say(&l);
                    }
                    crate::out::data(&id);
                }),
                ReleaseCmd::Prune => {
                    for l in release::prune(&p) {
                        crate::out::data(&l);
                    }
                    Ok(())
                }
                ReleaseCmd::Current => release::current(&p)
                    .map(|id| crate::out::data(&id))
                    .ok_or_else(|| "no current release".to_string()),
                ReleaseCmd::Previous => release::previous(&p, None)
                    .map(|id| crate::out::data(&id))
                    .ok_or_else(|| "no previous release".to_string()),
            };
            match r {
                Ok(()) => 0,
                Err(e) => {
                    crate::out::error(&e);
                    1
                }
            }
        }
        HostCmd::Unit { action, instance } => {
            let root = host::runner::instances::runner_root(&p)?;
            match action.as_str() {
                "of" => match host::runner::instances::unit(&p, &root, &instance) {
                    Some(u) => {
                        crate::out::data(&u);
                        0
                    }
                    None => 1,
                },
                "install" => {
                    crate::out::data(&host::runner::instances::install_unit(
                        &p, &root, &instance,
                    )?);
                    0
                }
                "uninstall" => {
                    host::runner::instances::uninstall_unit(&p, &root, &instance, &mut Stdout);
                    0
                }
                a => return Err(format!("unknown action {a}")),
            }
        }
        HostCmd::SyncStart {
            file,
            no_follow,
            install,
            from,
            allow_older,
        } => host::sync_job::start(
            &file,
            !no_follow,
            install
                .zip(from)
                .map(|(build, from)| host::sync_job::JobInstall {
                    build,
                    from,
                    allow_older,
                }),
        ),
        HostCmd::SeatCheck { unit } => host::master::seats::check(&unit),
        HostCmd::SyncRun { file } => host::sync_job::run(&file),
        HostCmd::SyncFollow { events } => host::sync_job::follow(events),
        HostCmd::Install {
            build,
            from,
            allow_older,
            job_wait,
            detach,
            events,
        } => host::update::channel::install_main(host::update::channel::InstallOpts {
            build,
            from,
            allow_older,
            job_wait,
            detach,
            events,
        }),
        HostCmd::Supervise { new, token, args } => {
            host::update::supervise::main(&new, &token, &args)
        }
        HostCmd::CheckUpgrade { from, json } => host::update::upgrade::main(from, json),
        HostCmd::SyncCancel => host::sync_job::cancel(),
        HostCmd::Names { target, n, org } => {
            let r = crate::runner_names::RunnerName::new(target::Target::parse(&target, org)?, n);
            crate::out::data(&format!("display {}", r.display()));
            crate::out::data(&format!("key {}", r.key()));
            crate::out::data(&format!("unit {}", r.unit()));
            crate::out::data(&format!("slice {}", r.slice()));
            crate::out::data(&format!("user {}", r.user()));
            crate::out::data(&format!("github-name {}", r.github_name(&host::hostname())));
            0
        }
        HostCmd::InstallRunner {
            url,
            labels,
            name,
            version,
            sha256,
        } => {
            let direct = version.as_deref().zip(sha256.as_deref());
            host::runner::instances::install_runner(
                &url,
                labels.as_deref(),
                name.as_deref(),
                direct,
            )?
        }
        HostCmd::SwapRunner {
            version,
            sha256,
            back,
        } => match (back, version, sha256) {
            (true, _, _) => host::runner::listener::swap_back()?,
            (false, Some(v), Some(s)) => host::runner::listener::swap(&v, &s)?,
            _ => return Err("--version and --sha256, or --back".into()),
        },
        HostCmd::NetworkCheck { when_due: true } => {
            host::master::network::when_due(&p, &mut Stdout)
        }
        HostCmd::NetworkCheck { when_due: false } => {
            match host::master::network::check(&p, &mut Stdout) {
                host::master::network::State::Ok => {
                    crate::out::data("network: jobs reach the internet, not the LAN (checked)");
                    0
                }
                host::master::network::State::Fail(e) => {
                    crate::out::error(&format!("network: {e}"));
                    1
                }
                host::master::network::State::Unknown => 1,
            }
        }
        HostCmd::Netns { action, key } => {
            if action == "up" {
                host::netns::up(&p, &key)?;
            } else {
                host::netns::down(&key)?;
            }
            0
        }
        HostCmd::ResetRunner { key } => {
            let said = host::runner::reset::reset(&p, &key)?;
            host::say(&format!("{key}: {said}"));
            0
        }
        HostCmd::NetProbe {
            denied,
            allowed,
            connect,
        } => host::master::network::probe(&denied, &allowed, &connect),
        HostCmd::StopJob { unit } => {
            if !crate::instance::valid_unit(&unit) {
                return Err(format!("not a runner unit: {unit}"));
            }
            match host::master::job_cgroup::kill_job(&unit) {
                Some(n) => {
                    crate::out::data(&format!(
                        "runyard: ended the job of {unit} ({n} process(es)); the runner stays online"
                    ));
                    0
                }
                None => {
                    crate::out::error(&format!(
                        "runyard: {unit} is not running, or not a runner unit of 0.18 (its job is not apart from its listener)"
                    ));
                    1
                }
            }
        }
        HostCmd::RunnerUpdate { release } => {
            host::runner::listener::follow(&host::runner::listener::FollowOpts { release })
        }
        HostCmd::Preflight { disk, network } => {
            let d: Vec<&str> = disk.iter().map(String::as_str).collect();
            let n: Vec<&str> = network.iter().map(String::as_str).collect();
            let mut out = Stdout;
            let r = (|| {
                if !d.is_empty() {
                    host::update::preflight::disk(&d, &mut out)?;
                }
                if !n.is_empty() {
                    host::update::preflight::network(&n, &mut out)?;
                }
                Ok::<(), String>(())
            })();
            match r {
                Ok(()) => 0,
                Err(e) => {
                    out.line(&e);
                    1
                }
            }
        }
    })
}

/// What `add` says when a person runs it (0.22): sync is the one way to give runners.
const ADD_BY_SYNC: &str = "a repository gets runners from your declaration: add it to serve in runyard.toml, then run runyard sync (add is what sync runs on a host; add --reregister registers a runner again after GitHub deleted its registration)";

/// What `add --allow-public` says since 0.21.
const ALLOW_PUBLIC_GONE: &str = "--allow-public was removed in 0.21: runyard never registers a runner to a public repository (anyone can open a pull request from a fork, and its jobs would run on the host). GitHub-hosted runners are free for public repositories";

fn run_remote(host: &str, cmd: Cmd) -> Result<i32, String> {
    match cmd {
        Cmd::Scratch(_) => Err(
            "scratch runs where you are; log in to the host and run `runyard scratch` there".into(),
        ),
        Cmd::Add(a) if a.allow_public => Err(ALLOW_PUBLIC_GONE.into()),
        Cmd::Add(a) => {
            if a.token_file.is_some() || a.removal_token_file.is_some() {
                return Err(
                    "--token-file is for the runner host; with --host the token comes from gh"
                        .into(),
                );
            }
            remote::add(
                host,
                &remote::RemoteAdd {
                    target: target::Target::parse(&a.target, a.org)?,
                    org: a.org,
                    instance: a.instance,
                    labels: a.labels,
                    set_runs_on: a.set_runs_on,
                    reregister: a.reregister,
                    count: a.count,
                },
            )
        }
        Cmd::Init(a) => remote::prepare(host, &prepare_opts("init", &a.run, false)?),
        Cmd::Update(_) => Err(HOSTS_BY_SYNC.into()),
        Cmd::Hook { .. } | Cmd::Host { .. } => {
            Err("this command runs on the runner host itself".into())
        }
        Cmd::Sync(_) => Err("internal error: sync is dispatched before --host".into()),
        Cmd::OsUpdate(a) => remote::passthrough(
            host,
            vec![
                "os-update".into(),
                "--drain-timeout".into(),
                a.drain_timeout.to_string(),
            ],
        ),
        Cmd::Start(a) => {
            let mut args = vec!["start".to_string()];
            args.extend(a.instances);
            remote::passthrough(host, args)
        }
        Cmd::Token(t) => match t.what {
            TokenCmd::Set { owner, token_file } => {
                if token_file.is_some() {
                    return Err("--token-file is for the runner host; with --host you are asked for the token here".into());
                }
                if !host::master::demand::valid_owner(&owner) {
                    return Err(format!("not a GitHub user or organization name: {owner}"));
                }
                let tok = token::prompt(&owner)?;
                let f = remote::TokenFile::new(
                    host,
                    remote::upload_private(host, &format!("{tok}\n"))?,
                );
                remote::passthrough(
                    host,
                    vec![
                        "token".into(),
                        "set".into(),
                        owner,
                        "--token-file".into(),
                        f.path().to_string(),
                    ],
                )
            }
            TokenCmd::Remove { owner } => {
                remote::passthrough(host, vec!["token".into(), "remove".into(), owner])
            }
            TokenCmd::List => remote::passthrough(host, vec!["token".into(), "list".into()]),
        },
        Cmd::Config(c) => {
            let mut args = vec!["config".to_string()];
            match c.what {
                ConfigCmd::List => args.push("list".into()),
                ConfigCmd::Get { key } => args.extend(["get".into(), key]),
                ConfigCmd::Set { key, value } => {
                    // checked here too, so that a typo does not cost an ssh round trip
                    config::check(config::key(&key)?, &value)?;
                    args.extend(["set".into(), key, value]);
                }
            }
            remote::passthrough(host, args)
        }
        Cmd::Status(s) => {
            let mut args = vec!["status".to_string()];
            if s.jobs > 0 {
                args.extend(["--jobs".into(), s.jobs.to_string()]);
            }
            if s.verbose {
                args.push("--verbose".into());
            }
            if s.json {
                args.push("--json".into());
                return remote::passthrough(host, args);
            }
            remote::status(host, &args, s.verbose)
        }
        Cmd::Doctor(d) => {
            if d.plain || d.json {
                let flag = if d.json { "--json" } else { "--plain" };
                let mut args = vec!["doctor".to_string(), flag.to_string()];
                if d.offline {
                    args.push("--offline".into());
                }
                return remote::passthrough(host, args);
            }
            remote::doctor(host, d.offline, d.verbose)
        }
        Cmd::Remove(r) => remote::remove(
            host,
            &remote::RemoteRemove {
                instance: r.instance,
                repo: r
                    .repo
                    .as_deref()
                    .map(|s| target::Target::parse(s, false))
                    .transpose()?,
                purge: r.purge,
                yes: r.yes,
                idle_only: r.idle_only,
            },
        ),
    }
}

fn prepare_opts<'a>(
    title: &'a str,
    r: &'a HostRunArgs,
    skip_if_current: bool,
) -> Result<remote::Prepare<'a>, String> {
    // The hosts get the build this program is: its release, or the development build of its
    // commit (checked and delivered; a host builds nothing).
    let build = crate::builds::own_build()?;
    Ok(remote::Prepare {
        title,
        repo_url: r
            .repo_url
            .clone()
            .unwrap_or_else(|| format!("https://github.com/{}.git", crate::builds::repo())),
        build,
        verbose: r.verbose,
        force: r.force,
        drain_timeout: (r.drain_timeout != 3600).then_some(r.drain_timeout),
        skip_if_current,
        then: None,
    })
}

/// `runyard update`: this machine only (also on macOS).
fn update_here(u: UpdateArgs) -> Result<i32, String> {
    let (code, _) = if let Some(c) = &u.dev {
        update::dev((!c.is_empty()).then_some(c.as_str()), u.verbose)?
    } else {
        update::release(u.release.as_deref(), u.verbose)?
    };
    Ok(code)
}

#[cfg(test)]
mod duration_tests {
    #[test]
    fn durations() {
        use super::duration;
        assert_eq!(duration("90"), Ok(90));
        assert_eq!(duration("90s"), Ok(90));
        assert_eq!(duration("30m"), Ok(1800));
        assert_eq!(duration("6h"), Ok(21600));
        assert_eq!(duration("1h30m"), Ok(5400));
        assert_eq!(duration("1h30m15s"), Ok(5415));
        for bad in ["", "h", "1x", "30m1h", "1h1h", "1.5h", "10m5"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }
}
