# Design decisions and unverified items

This document records why runyard works the way it does. When a decision changes, rewrite the section concerned and add the date and reason of the change.

## 1. Assumptions

- A handful of Linux machines run self-hosted GitHub Actions runners, mainly for the CI of private repositories. Public repositories stay on GitHub-hosted runners (a public repository lets anyone run code on a self-hosted runner through a pull request).
- Development is done on another machine (Linux or macOS); the runner hosts are Linux (Ubuntu, the release behind `ubuntu-latest`).
- A typical CI is a test suite split into shards that run in parallel, with an aggregate job deciding the result.

## 2. Decisions

### 2.0 Principle: workflows are free, the host refuses explicitly (2026-12-11)

A workflow is written as for GitHub-hosted runners, with nothing added for this host: no special steps, settings or variables are required of it. What the host does not allow, it refuses itself, explicitly, at the point where the rule applies, and the refusal says what was refused and why in words that need no further explanation (for example: a public repository is refused by `add` and `sync`, a job is refused when the disk is too full, a fork pull request never reaches these runners).

Resources follow the same rule. When jobs compete for CPU or memory, the first remedy is a limit that the host enforces (cgroup limits on the runner units, such as CPUQuota or AllowedCPUs, MemoryMax or MemoryHigh, set from the number of jobs allowed at once), not a setting a workflow must make. Defaults the host gives the job's environment (for example JULIA_NUM_THREADS in the runner's .env) only help; a workflow may override them, and the enforced limit still holds.

### 2.1 How close to GitHub-hosted runners

The OS matches `ubuntu-latest`: Ubuntu 26.04 LTS. `ubuntu-latest` moved from 24.04 to 26.04 between 2026-10-19 and 2026-11-19 (GitHub Changelog, 2026-09-17). The basic tools that the main actions expect, and `gh`, are installed too. As a result, most workflows are expected to work by changing `runs-on` only.

The GitHub-hosted image (actions/runner-images) is not reproduced as a whole. It is tens of GB, and keeping up with its versions and updates would be a large burden. Differences such as language toolchains are set up by each repository with `setup-*` actions. Nix is deliberately not part of the base: GitHub-hosted runners have no Nix, so relying on it would make workflows diverge between the two. `setup-*` works the same way on both.

### 2.2 Keeping jobs from leaving state behind

The runners are persistent, combined with a job-completed hook (`ACTIONS_RUNNER_HOOK_JOB_COMPLETED`), rather than ephemeral (unregistered after each job). Reasons:

- Re-registering ephemeral runners automatically needs credentials that can issue registration tokens (a PAT or a GitHub App private key) on the machine. We want to avoid that.
- Isolating jobs in VMs or containers (actions-runner-controller etc.) is too much management for a few small machines.

The hooks remove all job state, for every language. Keeping the Julia depot's `packages` and `compiled` would be faster, but to rule out tests passing thanks to leftovers from a previous job, every job starts clean. The hooks remove: everything in the home directory except the runner itself and the shell start-up files (including the Julia depot, `~/.cache`, `~/.cargo`, `~/.rustup`, `~/.npm`, `~/.m2`); everything in the work area except the runner's bookkeeping (`_PipelineMapping`, `_temp/_runner_file_commands`), including `_tool` and `_actions`; and entries in the temporary directories owned by the runner user. Speed is recovered, as on GitHub-hosted runners, with workflow-side caches (`julia-actions/cache` etc.).

Besides the job-completed hook, the job-started hook also cleans the home directory and the temporary directories, in case the completed hook did not run because of a power cut or a forced stop. The started hook does not clean the work area, because the runner downloads actions into `_actions` before the started hook runs (actions/runner, `JobExtension.cs`).

Processes left running by a job are stopped by the runner itself at the end (`process.clean` is on by default; actions/runner, `JobExtension.cs`).

### 2.3 Pull requests from forks

Pull requests from forks never run on these runners. Three layers prevent it:

1. Repository settings: private repositories do not run workflows for fork pull requests (the default).
2. Workflow expression: for fork pull requests, `runs-on` becomes `ubuntu-latest`.
3. Runner hook (`job-started.sh`): fails the job without running it if it is a fork pull request, or if it cannot determine whether it is one.

### 2.4 No sudo

GitHub-hosted runners allow passwordless `sudo`; these runners do not. If jobs could change the OS, the assumptions behind the hook cleanup would no longer hold. Workflows that need `sudo apt-get install` fail; required packages are added to `host/packages.txt` instead.

### 2.5 Toolchains come from setup-*

Julia comes from `julia-actions/setup-julia` with `Manifest.toml`, other languages from their `setup-*` actions. `actions/setup-python` needs the same Ubuntu release as GitHub-hosted runners, which is another reason to match the OS. juliaup is not installed: workflows use setup-julia, and juliaup keeps its state in the depot (`~/.julia/juliaup`), which is removed every time anyway.

### 2.6 Choosing the runner with a repository variable

`runs-on` is taken from the variable `CI_RUNS_ON`, so that jobs can go back to GitHub-hosted runners without changing the workflow while the hosts are down.

### 2.7 Hooks are not a trust boundary

The hooks run as the same user as the job, so they do not defend against a malicious job. A job could, for example, modify the runner itself (`~/actions-runner`) or the shell start-up files that the hooks keep, and affect later jobs. The purpose of the hooks is to keep state left by well-meaning jobs (packages, compiled output, configuration files, caches) from carrying over. Even so, so that a job cannot change the hooks' behaviour by setting environment variables through `GITHUB_ENV`:

- Settings are read only from the root-owned `/etc/runyard/runyard.conf`; environment variables of the same names are discarded.
- The home directory is taken from the passwd database, not from the `HOME` variable.
- Test mode (`RUNYARD_TESTING=1`) only takes effect when the hooks are outside the install location (`/opt/runyard/`).

### 2.8 Divergence from GitHub-hosted runners caused by clearing the tool cache

The GitHub-hosted image (Ubuntu 26.04, 2026-11-29) comes with some versions of Python (3.11 to 3.15), Node.js (22, 24, 26), Go (1.25 to 1.27), Ruby and PyPy in its tool cache. It has no Julia (actions/runner-images, `images/ubuntu/Ubuntu2604-Readme.md`). These runners clear the tool cache every time, so `setup-*` downloads even these versions every time.

This divergence is accepted, because:

- What is downloaded is the same distribution that the GitHub-hosted image contains (actions/python-versions etc.), so the toolchain the job sees is the same. Only the download time differs.
- For Julia there is no difference: GitHub-hosted runners also download it every time.
- Keeping the tool cache would carry over any changes a job made to it, which conflicts with starting every job clean.

Conversely, Rust (`~/.cargo`, `~/.rustup`), Java, Docker and others that come preinstalled on GitHub-hosted runners are absent here. Workflows that use them must set them up explicitly with `dtolnay/rust-toolchain`, `actions/setup-java` and so on. The same steps work on GitHub-hosted runners, so this does not stop the two from sharing workflows.

### 2.9 One command for administrators

Administrators use a single program, `runyard` ([cli.md](cli.md)). On their own machine it drives the hosts over SSH (`--host`, `sync`); on a host it is also the runner hooks, the update, the timers and the admin commands. Registration and removal tokens never appear on a command line: they are passed through a private file or the environment, and `config.sh` receives them through `ACTIONS_RUNNER_INPUT_TOKEN` (actions/runner, `CommandSettings.cs`) rather than `--token`. With `--host` and `sync`, tokens come from `gh` on the administrator's own machine, so the hosts keep no GitHub credentials.

### 2.10 The package holds no site's settings

runyard is a general tool. Everything that belongs to one site (host names, addresses, repository and user names, labels, limits, network details, notes on installing the machines) lives in the operator's own configuration repository, normally private, and reaches the hosts through `sync` (`fleet.toml`, [sync.md](sync.md)). Examples in the code, the tests and the documentation use reserved values: `example.com`, `192.0.2.0/24`, the GitHub owner `example`. The checks in section 2.12 enforce this mechanically.

### 2.11 Rust design rules

- **No panics in the program.** `unwrap`, `expect`, `panic!`, `unreachable!`, `todo!` and indexing that can panic are refused by the compiler outside tests (`#![deny(...)]` in `src/lib.rs`). A failure is a value (`Result`) that says what went wrong and why, and the command reports it in those words.
- **Strict input.** The declaration file is read with serde and unknown keys are refused (`deny_unknown_fields`), so a misspelt key is an error rather than a silently ignored line. The host's settings file is checked the same way by `doctor` (unknown or invalid settings fail), and `config set` refuses unknown keys and values out of range.
- **Make invalid states unrepresentable.** Values are parsed once into types at the edge (`Target`, instance names, settings with their ranges) and passed on as those types.
- **Planned (after 0.8.0):** typed errors (an error enum per module carrying the cause, instead of `String`), and side effects behind traits (systemd, apt, the GitHub API, ssh), so that tests replace them with fakes in-process instead of fake commands on `PATH`. Until then the fake commands in `tests/` stand in for them, and they must reproduce the real program's transformations (for example systemd's expansion of `$` in a transient unit's command line).

### 2.12 Checks before anything is published

`cargo xtask check-public` runs Gitleaks with the rules in `.gitleaks.toml` (secrets, plus rules for values that belong to one site: private addresses, `.local` host names, e-mail addresses other than reserved ones, home directories) and a denylist of the operator's own words kept outside the package (`denylist.txt` of the private configuration repository cloned to `~/.config/runyard`, or the file `RUNYARD_DENYLIST`; one term per line). It also runs clippy with the rules of section 2.11. CI runs it on every push and pull request, and the pre-commit hook runs it before every commit.

### 2.13 Distribution

Releases are built by `.github/workflows/release.yml` on a tag `vX.Y.Z` that equals the version in `Cargo.toml`: Linux x86-64 statically linked with musl (it runs on any host without a toolchain) and macOS aarch64, each checked to report the tagged commit, published with `SHA256SUMS` and a signed build provenance (artifact attestation). `install.sh` installs the binary for the machine only if its SHA-256 matches `SHA256SUMS` and its `--version` is the requested release (`tests/install.rs`); `RUNYARD_VERIFY_PROVENANCE=1` also verifies the provenance with `gh`. runyard is not published on crates.io.

The hosts install the release binary (0.17.0), or the published development build (0.21.0); a host never builds runyard:

- **Hosts follow releases.** `runyard update --host <host>` checks out the tag of the version you run (not the branch head), so the host's files and the binary come from the same commit. The Linux archive is downloaded and checked on your machine and copied to the host over SSH.
- **What is trusted.** The binary is installed only if (1) its SHA-256 matches `SHA256SUMS`, both fetched over HTTPS from the release; (2) its `--version` names the tag and the commit the host checked out, which ties it to the source the host already got with git; (3) it runs `--version` on the host. Both downloads come from the same GitHub repository as the source, so this trusts nothing the source build does not already trust. The provenance attestation is checked on your machine before the archive is copied (`install.sh`, `runyard update --host`), and by the host itself when it installs a build on its own (`follow`, below, with its read token).
- **When the download fails or does not verify:** the update stops before the drain: nothing is replaced and the runners keep working. There is no fallback to building: a detached checkout (a release or a development build) is never built.
- **Your machine** follows releases the same way: `runyard update` installs the latest release (or `--release vX.Y.Z`) over itself after the same checks, run on the program itself (`--version` must be the release build of the tag). A development build says so in `--version` (`dev build`).
- **The development build** (0.21.0) is what deno (`deno upgrade canary`) and bun (`bun upgrade --canary`) offer: after each successful CI of a push to `main`, `.github/workflows/dev.yml` builds that commit like a release and publishes it as the pre-release `dev-<commit, 12 digits>` (a draft first, with `runyard-dev-<commit>-<target>.tar.gz`, `SHA256SUMS` and a signed provenance, then published), and deletes the older development builds and their tags. One release per build, because a published release is immutable on GitHub (its assets and tag cannot change, and a deleted release's tag name cannot be used again), so nothing is replaced in place. Only the newest is kept (the provenance of each stays with GitHub), and GitHub's "latest release" never names a pre-release, so `runyard update` never takes it. `runyard update --dev` installs it after the same checks: SHA-256, provenance signed by `dev.yml` from `refs/heads/main` at the commit its name gives (`gh attestation verify --signer-workflow --source-ref --source-digest`), and `--version` a pre-release version of that commit with `dev build`. Without `--dev`, `runyard update` goes back to the latest release, so nobody stays on a development build by accident. A host gets the build your machine runs: a development build only if it is the published one (its commit), delivered and checked like a release (`install-cli.sh --prebuilt` with `dev@<commit>`; the checkout goes to that commit). Until 0.20, `--dev` built from a checkout here and on the host.
- **A host installs new builds by itself** (0.21, setting `follow`: `release`, the default; `dev`; or `off`), so that no one has to remember `runyard update --host` or pick its flags right. In its OS maintenance window, before the OS updates, `runyard-os-update` looks once for the latest release (or the newest development build). If it is newer, the host does what `update --host` does from your machine: it downloads and checks the archive (SHA-256 and provenance, with `gh` and the host's read token), puts the checkout at the build's commit (git runs as the checkout's owner), has `install-cli.sh --prebuilt` check and stage it, and starts the update (`runyard host update --detach`, the unit `runyard-update`: drain, switch, start, or back to the previous release). The OS updates wait for the next check. It never installs an older version than it runs: a host on a development build of 0.21.0 that follows `release` waits for 0.21.0; going back is `runyard update --host` from your machine. Without a read token, or when the provenance does not verify, nothing is installed, and `status` and `doctor` say why (fail closed). The record is `/var/lib/runyard/follow/last`. `runyard sync` therefore updates only a host that cannot do this (before 0.21, or `follow = "off"`), and shows the versions of the others; `runyard sync --now` has each host look at once (`runyard host follow-now`). Tests lay out what is published (`RUNYARD_DOWNLOAD_BASE`) and never ask GitHub (`tests/os_update.rs`; the decision is `host::follow::decide`).
- **The new version decides whether it can take the host over** (0.21, `runyard host check-upgrade`, `src/host/update/upgrade.rs`). A host follows breaking versions too, and no older version is kept alive with fixes, so a new version moves the host's state, units and settings to its own form by itself. What it cannot decide alone stops the update before anything changes: a setting in `/etc/runyard/runyard.conf` that it does not take (an invalid value, or a name it does not know and cannot classify), or a version in use older than it takes over (0.16). The check lives in the new version, because only the new version knows what it changed; a release that retires a setting whose value matters, or changes what one means, adds the case there. It runs twice: `follow` runs the staged program's `check-upgrade --from <version in use> --json` before it starts the update (a refusal puts the checkout back, records `blocked` with what to change, and the next window tries again), and every update's bootstrap runs it as its first step after the pre-flight checks, so `runyard update --host` from your machine stops at the same place. `status`, `doctor` and `sync`'s plan show what to change; a program that cannot answer counts as needing a person.
- **The version in use watches the new one** (0.21, `runyard-update`, `src/host/update/supervise.rs`). A new version that switches but does not work cannot be trusted to undo itself. So when the host updates itself, `follow` copies the program in use to `/var/lib/runyard/update/runyard-update` and has that copy run the update (the unit `runyard-update`). The copy keeps the role's name in `ps` and the journal, and neither the switch nor the pruning of old releases can take it away. It runs the new program's bootstrap as its child and then checks the host. The program in use must say the version the new one said, `runyard-master` must come up within 90 s, and `doctor --plain --offline` (the better of three looks, 20 s apart) must find no more failures than before the update. If any of these fails, it goes back to the previous release the way `host rollback` does: drained, no job cut, `runyard-master` started again. It also records the build in `/var/lib/runyard/follow/bad`, and `follow` never installs that build again; the next one is installed as usual. `status`, `doctor` and `sync` show the record (`rolled-back`). An update that fails before the switch is left to the bootstrap, which starts the runners again as always. `runyard update --host` from your machine is not watched this way, because you watch it yourself.
- **Rollback** is the existing one: the binary is staged in a new release directory, switched with one rename while the runners are drained, and switched back if the runners do not start with it.
- **Needs a public repository**: the assets of a private repository's release cannot be downloaded without credentials, and the hosts keep none.

### 2.14 The runners' own version (0.18)

actions/runner updates itself: the listener downloads a new version, starts a script that swaps the files, and exits. GitHub requires a new version within 30 days of its release, and at once after a critical update (the listener then exits with 7). Since 0.18 runyard keeps the version instead:

- **Registered with `--disableupdate`**, so GitHub sends the runner no update. systemd then runs `bin/Runner.Listener run --startuptype service --once` directly, with what actions/runner's own service wrapper (`bin/runsvc.sh` and `RunnerService.js`) does written as unit settings: SIGINT to stop, no restart after exit 1 (terminated), 5 (session conflict) or 7 (version deprecated), a restart after 5 s otherwise, at most 60 in 10 minutes. `--once` gives one job per start: the listener leaves any other job request for another runner and ends after its job; the restart passes the seat check again, which refuses it during an update or OS maintenance. So a drain never waits for a job a runner took after the drain began (0.19 runners took the next job in the moment between the end of one and the drain's next look). actions/runner prints that `--once` may be deprecated in future; if it goes, just-in-time runners are the way to the same behaviour. No shell or node process stays per runner. Self-update and direct start do not mix: under the unit the update script would be stopped with the listener.
- **The record says how a runner starts** (`"start": "direct"` and `"runner_version"` in /etc/runyard/instances/<key>.json, root-owned); the runner's directory is never read for it. Runners registered before 0.18 keep runsvc.sh and update themselves until `sync` registers them again (`add`, each runner only while idle: same name, GitHub replaces the registration).
- **runyard-runner-follow.timer** (hourly) asks GitHub for the latest release (with a read token when the host has one), downloads the linux-x64 tarball once, and checks it against the SHA-256 that GitHub publishes with the asset (its `digest`). Idle runners get the new files from their own user (`host swap-runner`; root writes nothing in a runner's directory); the registration and `.env` stay. The first runner is a canary: started and required to stay up without a restart for 30 s; if it does not, it gets its old files back, the version is recorded as bad and no runner gets it. A busy runner moves at the next hour; a runner on standby moves once a canary has passed. `host/runner.lock` stays as the lowest version a new runner gets.

### 2.15 Jobs and the network; the runner unit (0.18)

A job runs code from the repository, its dependencies and, for pull requests from branches, its contributors. On a machine in a lab or an office the LAN behind it holds what the internet does not see. So jobs get the internet and not the LAN, by systemd's per-unit IP access lists (cgroup BPF), not by a firewall of the host, which would also cut the host's own administration and is easier to change by hand.

- The lists name ranges, not interfaces: a new or renamed interface changes nothing, and directly connected subnets that are public addresses (a university network) are added from `ip -j addr`.
- Exceptions carry their reason in the setting itself, so that the list explains itself on the host.
- systemd accepts the settings on a kernel that cannot apply them and says nothing. A restriction that may silently not hold is worse than none that is known. Hence the check in a unit of its own with the same lists before any runner goes online, and again every 10 minutes; a failure keeps every runner offline (fail closed) and is reported.
- Bandwidth is not divided; the jobs share the link as any processes do.
- Not done: logging each refused connection. systemd's lists drop the packet in the kernel and count it per unit (`IPEgressBytes`), and an nftables table only for logging may follow.

The runner unit is hardened with systemd's sandboxing options that do not change what a workflow on a GitHub-hosted runner may expect from the filesystem it can write (its home, its work directory, `/tmp`). `ProcSubset=pid` is not set: it hides `/proc/meminfo` and `/proc/cpuinfo`, by which tools size their threads and memory.

### 2.16 Limits of GitHub's that the host keeps to (0.18)

GitHub removes a self-hosted runner after 14 days without a connection, runs a self-hosted job for at most 5 days, keeps a job queued for at most 24 hours, and requires a runner version within 30 days of its release. Seats keep runners offline on purpose, so the first is runyard's to prevent: a runner on standby for 7 days gets a seat for a while (`runyard_scheduler::seats::keepalive`), only from an idle runner that no queued job needs, and `doctor` reports 10 and 12 days. The time last online is kept on the wall clock in `/var/lib/runyard/seen/` (it outlives reboots); a runner never seen counts from the first record, so that installing 0.18 moves no seat by itself. The version is §2.14. The 5-day and 24-hour limits are GitHub's to enforce and not changed here.

### 2.17 doctor assumes leaks nobody thought of (0.18)

A check for each failure we know finds only those. So `doctor` sorts what it sees against what is expected (an allowlist), and reports everything else as unknown instead of passing over it; there is no setting that silences a finding, only a declaration of an expected service with its reason. What crosses a boundary runyard keeps (a runner user's process outside its unit, sudo for a runner user) fails. The sorting is a pure function in `runyard-scheduler` (`inventory`), tested with invariants: nothing the list does not name is ever expected. A single look misses what grows slowly, so a summary of each hourly look is kept for a week, and `doctor` reports what appeared and what kept growing while no job ran. Listening sockets are not sorted separately: a job's are inside its unit, whose network lists (§2.15) keep the LAN out in both directions.

### 2.18 The job apart from its runner (0.18)

The unit of a runner holds its listener (its session with GitHub) and its job. A limit on the unit alone treats them as one: a job that runs out of memory could take the listener with it (systemd's default `OOMPolicy=stop` stops the unit), and only the whole job could be stopped by finding its processes. So the unit delegates its cgroup: systemd starts the listener in `listener` (`DelegateSubgroup=`), and runyard-master, as root, moves whatever the listener starts into `job` (root-owned, `memory.oom.group=1`). The unit's limits (the share, the budget, tasks, the network lists) still hold for both together. Jobs get no write access to cgroups (`ProtectControlGroups=yes`): a writable delegated tree (`ProtectControlGroups=private`) would let the job move itself back into `listener`. The cost is that a process the job starts stays in `listener` until the next look (2 s). Not done: per-process limits inside a job, and a longer grace on stop than `TimeoutStopSec`.

## 3. Verified and unverified items

### 3.1 Checked against primary sources (2026-12-11)

| Item | Result | Source |
|---|---|---|
| Billing of self-hosted runners | free, and does not reduce the included quota. The USD 0.002/minute charge announced on 2025-12-16 was postponed with no new date | GitHub Docs, "How use of GitHub Actions is measured", "Billing and usage"; update to GitHub Changelog 2025-12-16 |
| GitHub Free included usage | worth USD 12 a month (expressed in money, not minutes). Linux 2-core is USD 0.006 per minute, so about 2,000 minutes | GitHub Docs, "How use of GitHub Actions is measured", "Actions runner pricing" |
| Rounding | each job is rounded up to the whole minute | GitHub Docs, "Actions runner pricing" |
| Windows and macOS prices | Windows 2-core USD 0.010, macOS USD 0.062 (about 1.7 and 10 times Linux 2-core) | same |
| `ubuntu-latest` for private repositories | 2 CPU, 8 GB RAM, 14 GB SSD (public repositories: 4 CPU, 16 GB) | GitHub Docs, "GitHub-hosted runners" |
| Release behind `ubuntu-latest` | Ubuntu 26.04. The runner table in GitHub Docs still says 24.04, but the actions/runner-images README (2026-12-10) and the Changelog (2026-09-17) say 26.04 | actions/runner-images README |
| Contexts allowed in `runs-on` | `github`, `needs`, `strategy`, `matrix`, `vars`, `inputs` | GitHub Docs, "Contexts" |
| `runner.environment` | set by the runner to `github-hosted` or `self-hosted`; not in the official documentation (github/docs issue 32443) | actions/runner, `JobRunner.cs` |
| Order of the job-completed hook | post steps are kept on a stack and the hook is pushed first, so it runs after the post steps of `actions/checkout` and others | actions/runner, `JobExtension.cs`, `ExecutionContext.cs` |
| Runner library dependencies | the runner's bundled `installdependencies.sh` tries libicu80 and older candidates in turn; `bootstrap.sh` runs it | actions/runner, `src/Misc/layoutbin/installdependencies.sh` |
| Latest runner | 2.339.0. The SHA-256 of the linux-x64 package on the release page matched the value computed from the downloaded tarball | actions/runner release v2.339.0 |
| GitHub-hosted tool cache | some versions of Python, Node.js, Go, Ruby and PyPy; no Julia (image 20261129.15.1) | actions/runner-images, `images/ubuntu/Ubuntu2604-Readme.md` |
| Runner cleanup | at the end, stops processes left by the job (`process.clean` on by default); downloads actions before the job-started hook | actions/runner, `JobExtension.cs` |
| `setup-python` support | on self-hosted runners, only on the Ubuntu releases GitHub-hosted runners use. Builds for Ubuntu 26.04 are published | actions/setup-python, `docs/advanced-usage.md`; actions/python-versions, `versions-manifest.json` |
| Self-hosted limits | 5 days per job, 24 hours in the queue | GitHub Docs, "Actions limits" |

### 3.2 Static checks and simulated tests

- The shell scripts in `host/` and `tests/` produce no warnings with shellcheck 0.11.0.
- The workflows in `.github/workflows/` and `templates/workflows/` produce no warnings with actionlint.
- The checks in `tests/test-*.sh` and `cargo test` pass. Those of `tests/hooks.rs` (a simulation in a temporary directory, not called from a runner). Removing parts of the hooks' checks or cleanup makes the corresponding tests fail, and test mode is disabled for hooks placed in the install location.

### 3.3 Verified on real hardware

| Item | Result |
|---|---|
| The host bootstrap completes on Ubuntu 26.04.1 LTS (including `installdependencies.sh` finding a libicu version) | ran successfully on a 4-core x86-64 machine with 20 GB RAM |
| Runners register, take jobs, and the hooks read the job's event | seen in job logs of private repositories |

### 3.4 Unverified items

| Item | How to check |
|---|---|
| Seats (0.8.0; 0.18: on standby with the unit stopped, runyard-master): runners beyond the limit stay offline and take turns; lowering the limit cuts no job | run on a host with more runners than seats |
| `sync --apply` as a transient unit on a real host | run it against a test declaration |
| The runner passes `GITHUB_WORKSPACE`, `GITHUB_EVENT_PATH` etc. to the hooks (in the source, hooks run through the same mechanism as ordinary script steps) | run a job on the machine and read the hook log |
| `runner-hardening.conf` (NoNewPrivileges, PrivateTmp, ProtectSystem, ProtectHome, PrivateDevices and the rest, 0.18) does not break the runner or setup-* | run a job on the machine |
| Jobs are refused the LAN and reach the internet (0.18); `host network-check` passes on the real kernel | `sudo runyard host network-check` on the host, then a job that runs `curl` to a LAN address and to github.com |
| `setup-julia` and `setup-python` work on these runners | run them in a test repository |
| `runs-on` with `fromJSON` resolves as intended | same |
| Removing `_temp`, `_tool` and `_actions` in the job-completed hook does not break the runner's post-processing (in the source, missing files are skipped) | run a job and check the result of the `Complete runner` stage |
| Caches such as `julia-actions/cache` are restored and saved on these runners | push to main in a test repository |
| Codecov upload via OIDC succeeds from these runners | push to main in a test repository |

## 4. References

- GitHub Docs, Running scripts before or after a job (self-hosted runners)
- GitHub Docs, Self-hosted runners reference (the 30-day limit when automatic updates are disabled)
- GitHub Docs, How use of GitHub Actions is measured; Billing and usage; Actions runner pricing; Actions limits; Contexts; GitHub-hosted runners
- GitHub Changelog, Update to GitHub Actions pricing (2025-12-16, postponed in an update)
- GitHub Changelog, Ubuntu 26 generally available and latest migration (2026-09-17)
- actions/runner (source of v2.339.0), actions/runner-images README (2026-12-10)
- actions/setup-python `docs/advanced-usage.md`, actions/python-versions `versions-manifest.json`, actions/runner-images `Ubuntu2604-Readme.md`
