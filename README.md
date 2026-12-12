# runyard

[![CI](https://img.shields.io/github/actions/workflow/status/yamanori99/runyard/lint.yml?branch=main&style=flat&label=CI)](https://github.com/yamanori99/runyard/actions/workflows/lint.yml)
[![Release](https://img.shields.io/github/v/release/yamanori99/runyard?style=flat)](https://github.com/yamanori99/runyard/releases/latest)
[![License: MIT](https://img.shields.io/github/license/yamanori99/runyard?style=flat)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange?style=flat)](Cargo.toml)

Run a yard of self-hosted GitHub Actions runners on your own Linux machines, so that the CI of your private repositories runs there with the same workflows as on GitHub-hosted runners.

> [!CAUTION]
> runyard is experimental software developed by one person for a small set of their own machines. It runs as root on its hosts and changes systemd units, users and packages there. Some failure modes have been checked only against stand-ins and a containerised systemd, not on real hosts (see [docs/failure-modes.md](docs/failure-modes.md)), and its commands, settings and host layout may still change incompatibly between 0.x versions. Please bear this in mind before you put it on machines you care about.

- **The same workflows.** The hosts run the Ubuntu release behind `ubuntu-latest`, with the basic tools the common actions expect and `gh`. Toolchains come from `setup-*` actions, as on GitHub. One repository variable (`CI_RUNS_ON`) chooses between your hosts and GitHub-hosted runners; delete it and the jobs go back to GitHub.
- **Every job starts clean.** Hooks remove all job state (home directory, tool cache, work area, temporary files) at the start and end of every job; speed comes from workflow-side caches, as on GitHub.
- **The host refuses what it does not allow, and says why.** Workflows need nothing special. Public repositories and pull requests from forks never run on your hosts; a job is refused, with the reason, when the disk is too full or it reaches a runner that holds no seat.
- **One declaration.** Hosts, repositories, runner counts and limits are declared in one file in your own (private) configuration repository; `runyard sync` makes the hosts match it ([docs/sync.md](docs/sync.md)). runyard itself contains no site's settings.
- **Updates never cut a job.** Updates, OS maintenance, removals and limit changes wait for running jobs, run on the host to their end even if your terminal closes, and leave every enabled runner running however they end ([docs/failure-modes.md](docs/failure-modes.md)).

**Status: experimental.** Releases are published on GitHub Releases (section 5). What has been checked, and what has not been checked on a real host, is in [docs/failure-modes.md](docs/failure-modes.md) and section 3 of [docs/design.md](docs/design.md).

## 1. Overview

A host runs runners for one or more repositories. Each repository gets several runners per host (by default as many as the host may run jobs at once, `max-concurrent-jobs`), so a matrix runs side by side. Each runner has its own Unix user and directory under `/srv/runyard`, and every name is derived from the repository: `status` shows `owner/repo #n`, GitHub `<host>-<n>`, systemd `runyard-runner@owner.repo.n` in the slice `runyard-owner_repo.slice`. Only as many runners as jobs may run are online at a time; the others wait offline for a seat. With a read token on the host, seats go to the repositories whose jobs are queued; without one, runners take turns ([docs/cli.md](docs/cli.md), "Seats").

What runs on a host (a host with three runners of one repository, one of them online). Every process of runyard carries the name of its role: the program is one file, and `runyard-master`, `runyard-wreck` and `runyard-clerk` are links to it. Lines drawn with `┊` are not processes: runners on standby have none, so a process viewer (`ps -ef --forest`, `top`, `systemd-cgls`) does not show them; `runyard status` does.

```
systemd
├─ runyard-master                      resident (runyard-master.service): gives the seats,
│  │                                   checks that jobs cannot reach the LAN, shares memory
│  ┊ standby: owner.repo.2, .3         not processes: runners offline on GitHub, waiting for
│  ┊                                   a seat; runyard-master starts one when a seat frees
├─ runyard-wreck                       every 2 minutes, for a moment (runyard-wreck.timer): starts
│                                      what an interrupted update or a crash left stopped
└─ Runner.Listener                     resident while its runner holds a seat
   │                                   (runyard-runner@owner.repo.1.service)
   └─ Runner.Worker                    one job, from its start to its end
      ├─ runyard-clerk job-started     for a moment: refuses what may not run, cleans
      ├─ bash, julia, cargo, ...       the steps of the job
      └─ runyard-clerk job-completed   for a moment: cleans
```

When a runner's unit starts, `runyard host seat-check` decides in a moment whether it holds a seat. The other timers (`runyard-clock`, `runyard-cleanup`, `runyard-runner-follow`, `runyard-os-update`) run `runyard` for a moment each. Each runner's unit keeps its job apart from its listener (the cgroups `listener` and `job`), so that ending a job leaves the runner online.

No label names a host, so `CI_RUNS_ON` stays the same when hosts are added: declare the repository on the new host too, and GitHub sends its jobs to whichever host has an online, idle runner.

## 2. Usage

### 2.1 Changing the workflow

Replace `runs-on: ubuntu-latest` with an expression that reads the repository variable `CI_RUNS_ON`. Pull requests from forks always run on GitHub-hosted runners, whatever the variable says.

```yaml
runs-on: ${{ fromJSON((github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name != github.repository) && '"ubuntu-latest"' || vars.CI_RUNS_ON || '"ubuntu-latest"') }}
```

Then create the variable `CI_RUNS_ON` under the repository's Settings > Secrets and variables > Actions > Variables, with this value:

```json
["self-hosted","Linux","X64","lab"]
```

A fixed `runs-on: [self-hosted, lab]` works too, but then a job waits for good when no host is up. With `serve = ["<owner>"]` in the declaration ([docs/sync.md](docs/sync.md)), `runyard sync` finds the repositories that use either form and adds their runners; the repository needs nothing else.

Deleting the variable sends jobs back to GitHub-hosted runners without changing the workflow. This is the fallback while your hosts are down. `runyard sync` and `runyard add --set-runs-on` set the variable for you. A template is in [templates/workflows/julia-ci.yml](templates/workflows/julia-ci.yml).

### 2.2 Every job starts clean

Like GitHub-hosted runners, these runners start every job from a clean state. Hooks on the runner remove the following at the start and at the end of each job, for every language.

- Almost all of the home directory: the Julia depot (`~/.julia`, including packages and compiled), `~/.cache` (pip, uv, etc.), `~/.local`, `~/.cargo`, `~/.rustup`, `~/.npm`, `~/.m2`, `~/.gradle`, `~/.gitconfig` and so on. Only the runner itself and the shell start-up files such as `~/.bashrc` remain.
- The work area: the contents of the workspace, `_temp`, the tool cache (`_tool`, toolchains fetched by `setup-*`), the action cache (`_actions`) and the work directories of other repositories.
- Entries in `/tmp`, `/var/tmp` and `/dev/shm` owned by the runner user.

A test therefore never passes because of packages or compiled output left by a previous job. Where speed matters, use workflow-side caching, as on GitHub-hosted runners. The cache is stored in GitHub's cache service, so the same steps work on both kinds of runner (not yet verified on these runners). How the hooks and the caches (including JETLS installed as a Pkg app) fit together is in [docs/caching.md](docs/caching.md).

```yaml
- uses: julia-actions/setup-julia@v3
  with:
    version: "1.13"
- uses: julia-actions/cache@v3
```

### 2.3 Languages other than Julia, and tools

Set up toolchains with `setup-*` actions: `julia-actions/setup-julia` with `Manifest.toml` for Julia, `actions/setup-python` for Python, `dtolnay/rust-toolchain` for Rust, `actions/setup-java` for Java and `actions/setup-node` for Node.js. The same steps work on GitHub-hosted and these runners. Fetched toolchains are removed at the end of each job, so they are fetched again every time. A Python example is in [templates/workflows/python.yml](templates/workflows/python.yml).

`actions/setup-python` works on self-hosted runners only on the Ubuntu releases that GitHub-hosted runners use (according to the setup-python documentation). `actions/python-versions` publishes builds for Ubuntu 26.04 ; this is one reason the OS matches `ubuntu-latest`. Whether it actually works on these runners has not been verified.

## 3. Differences from GitHub-hosted runners

| Item | GitHub-hosted (`ubuntu-latest`) | runyard host |
|---|---|---|
| OS | the Ubuntu release behind `ubuntu-latest` | the same release, installed by you |
| Machine | a fresh virtual machine per job | the same machine is reused; all job state is removed at the start and end of each job (section 2.2) |
| `sudo` | available without a password | not available: add the packages a job needs to the host's package list instead |
| Preinstalled tools | many (toolchains, Docker, browsers, ...) | basic tools and `gh` only; toolchains come from `setup-*` actions |
| Caches | the tool cache holds some toolchains; language caches are restored from workflow caches | empty at the start of every job; workflow caches work the same way |
| Concurrency | practically unlimited | at most `max-concurrent-jobs` jobs per host; further jobs wait on GitHub (or go to another host), not on the host |
| CPU and memory | a fixed size per job, set by GitHub's runner type | the host's own, shared by the jobs that run at once ([docs/cli.md](docs/cli.md), "Memory") |
| Forks and public repositories | run | never run on your hosts |

What each limit is on a given host follows from its resources and its settings (`runyard config list`); `runyard status` and `runyard doctor` show the values in use. For example, a host with 16 GiB of memory that runs 4 jobs at once keeps 2 GiB for the system and gives each job a share of 3.5 GiB, which a job may exceed while the others leave memory free.

## 4. Notes

- The hooks run as the same user as the job, so they do not protect against a malicious job (they cannot stop it from modifying the runner itself, for example). Register only trusted repositories; each runner has its own user.
- If free disk space is below the minimum (`min-free-gib`, default 20) when a job starts, the job is refused with the reason.
- While your hosts are down, jobs stay queued on GitHub. Delete `CI_RUNS_ON` to send them to GitHub-hosted runners.
- Once a night (by default 18:00 to 21:00 UTC, hosts 20 minutes apart), each host installs OS updates with its runners drained, and reboots only if an update requires it. A job running past the window is not cut off: that night's update is skipped. See `runyard config list` (`os-update*`).
- Self-hosted runners are free of charge according to GitHub's documentation (Billing, "How use of GitHub Actions is measured"; Actions, "Billing and usage").

## 5. The runyard command

`runyard` ([docs/cli.md](docs/cli.md)): `sync` makes the hosts match your declaration, `init` takes a freshly installed host to a ready state, `add` and `remove` register and unregister a repository's runners, `status` shows what every runner is doing, `doctor` checks a host, `update` brings your machine and the hosts to the current version, `os-update` runs OS maintenance now, `config` changes a host's settings, `token` gives a host a read token to see queued jobs, and `scratch` gives a throwaway shell that leaves no caches behind. With `--host <host>` it runs from your machine and takes tokens from `gh` there; the hosts keep no GitHub credentials.

Install the release binary for your machine (Linux x86-64, statically linked, or macOS on Apple silicon; no Rust needed). `install.sh` checks it against the release's `SHA256SUMS` and installs nothing if it does not match:

```sh
curl -fsSL https://raw.githubusercontent.com/yamanori99/runyard/main/install.sh | RUNYARD_REPO=yamanori99/runyard sh
```

After that, `runyard update` installs the latest release over itself, and `runyard update --host <host>` gives a host the release you run: the host's checkout goes to the release's tag, and the Linux binary, checked on your machine against `SHA256SUMS` and its build provenance (`gh attestation verify`), is copied to the host, checked again and installed. The hosts build nothing.

Development builds are used only when asked for: `runyard update --dev` builds from your clone (`git clone https://github.com/yamanori99/runyard ~/runyard`, needs Rust), and `runyard update --host <host> --dev` has the host build the head of the default branch. `runyard --version` says which it is: `runyard 0.17.0 (abc1234)` for a release, `runyard 0.17.0 (abc1234, dev build)` otherwise; `status` and `doctor` show it for each host, and `doctor` warns about a development build. runyard is not published on crates.io.

## 6. Checking changes locally

```sh
cargo fmt --check && cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace     # also drives the built program against stand-ins (testkit)
shellcheck -x host/*.sh install.sh
actionlint .github/workflows/*.yml templates/workflows/*.yml
cargo xtask check-public --worktree # secrets and site-specific values (Gitleaks)
cargo xtask systemd-test            # the real systemd 259 in a container (needs Docker)
```

The tests in `tests/*.rs` run the built program against stand-ins of `systemctl`, `journalctl`, `systemd-run`, `apt-get`, `ssh` and `gh` (the `testkit` crate), with real signals and real `flock` locks. The hook test that acts as two users needs root and `setpriv`; elsewhere it is skipped and says so. [docs/testing.md](docs/testing.md) describes the layers.

## 7. Layout

```
src/                  the program (Rust): the command, the hooks, updates, maintenance, sync
  host/                 what runs on the host (bootstrap, drain, releases, hooks, seats, runyard-master, OS maintenance, sync job)
host/                 files for the host; the program embeds them
  install-cli.sh        stage 0: builds the program on the host with a temporary Rust toolchain (root)
  bootstrap.sh          builds, then runs `runyard host bootstrap` (root)
  run-update.sh         builds, then runs `runyard host update`: the update, detached from the session (root)
  runyard.conf       default settings (installed once; change them with `runyard config` or `sync`)
  packages.txt          packages installed with apt
  runner.lock           the lowest runner version and its SHA-256 (newer ones: runner-follow)
  conf/                 apt and needrestart settings (no automatic reboot by unattended-upgrades)
  systemd/              timers, services and the runner unit template
sched/                the scheduler's decisions as pure functions (who holds the job slots, what a job may use); no I/O
templates/            workflow templates to copy into your repositories
docs/                 the command, sync, design, failure modes, caching, testing
tests/                tests that drive the built program against stand-ins; systemd/ for the real-systemd test
testkit/              the stand-ins (one program, `runyard-fake`) and helpers of the tests
xtask/                `cargo xtask`: check-public, systemd-test
install.sh            installs a release binary after checking its SHA-256
```

## 8. License and security

runyard is licensed under the MIT License ([LICENSE](LICENSE)). Releases and their changes are listed in [CHANGELOG.md](CHANGELOG.md).

Please report security problems privately through GitHub's "Report a vulnerability" on this repository's Security tab, not in a public issue.
