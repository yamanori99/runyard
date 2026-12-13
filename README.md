# runyard

[![Release](https://img.shields.io/github/v/release/yamanori99/runyard?style=flat-square&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases/latest)
[![Development build](https://img.shields.io/github/v/release/yamanori99/runyard?include_prereleases&sort=date&filter=*-DEV.*&display_name=release&style=flat-square&label=dev&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/yamanori99/runyard/lint.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=white)](https://github.com/yamanori99/runyard/actions/workflows/lint.yml)
[![License: MIT](https://img.shields.io/github/license/yamanori99/runyard?style=flat-square&logo=opensourceinitiative&logoColor=white)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange?style=flat-square&logo=rust&logoColor=white)](Cargo.toml)

runyard runs self-hosted GitHub Actions runners on your own Linux machines, so that the CI of **your private repositories** can run there with the workflows you already have for GitHub-hosted runners.

> [!CAUTION]
> Experimental, by one person for their own machines. It runs as root on its hosts, some failure modes are tested only in containers ([docs/failure-modes.md](docs/failure-modes.md)), and 0.x versions may break compatibility. It is language-agnostic, but tested mainly with CI jobs for Julia, Rust, Python, R and Lean: problems seen only with other toolchains may take longer to fix.

<p align="center"><a href="docs/images/overview.svg"><img src="docs/images/overview.svg" width="100%" alt="Your workstation, GitHub and runner hosts 1 to n, with the steps 0 to 4 listed below; arrows point where things go"></a></p>

0. **Install** runyard on your workstation (the machine you work at) from its GitHub releases (checked before it is installed).
1. **`runyard init`** prepares each host over SSH.
2. **Declare** hosts and repositories in `fleet.toml`, ideally in a private repository of your own.
3. **`runyard sync`** makes the hosts match it over SSH, and through `gh` registers their runners with your repositories and sets `CI_RUNS_ON`. Your admin rights stay on your workstation; a host holds at most a read-only token.
4. **Each host works on its own.** `runyard-master` asks GitHub which jobs wait, the runners take them and send back their logs and results, and the host installs new runyard builds from the releases in its maintenance window. All of it connects out to GitHub; a host needs no open port.

Once that is done, this is what happens each time you push:

<p align="center"><a href="docs/images/job-flow.svg"><img src="docs/images/job-flow.svg" width="100%" alt="How a job reaches a host, in the five steps listed below"></a></p>

1. You push (a pull request from a fork always runs on GitHub-hosted runners).
2. GitHub queues the job for the labels in `CI_RUNS_ON`. `runyard-master` gets the queue with a read-only token; without one, the runners take turns.
3. It gives a free seat to a runner of that repository, which comes online.
4. The runner gets the job from GitHub and runs it; `runyard-clerk` checks it first and cleans up after.
5. The log and the result appear on GitHub, as for a GitHub-hosted runner.

## Background

runyard started in a small research group. A few office desktops had fallen out of use, and the question was whether, with Linux installed, they could run the CI of the group's private repositories. GitHub-hosted runners are convenient, but private repositories have a limited number of minutes, and the machines are small. What began as a few shell scripts on one machine became this tool.

Its aim is runners that a workflow written for `ubuntu-latest` can use unchanged:

- **Workflows stay as they are.** Only `runs-on` changes, and it reads a repository variable: delete the variable and your jobs go back to GitHub-hosted runners.
- **Every job starts clean**, as on GitHub. Nothing a job leaves behind (caches, toolchains, files, processes) reaches the next one.
- **The host enforces its limits; the workflow declares none.** Jobs share CPU and memory without being sized ([Resources per job](#resources-per-job)); what may not run (public repositories, pull requests from forks, a job when the disk is full) is refused with the reason in the job's log.
- **One file describes everything.** Hosts, repositories and limits are declared in a file in a private repository of your own, and `runyard sync` makes the hosts match it. runyard itself holds no site's settings.
- **Maintenance never cuts a job.** Updates and the nightly OS updates wait until running jobs are done, and run to their end on the host even if your terminal closes.

## Getting started

You need:

- one or more machines with a fresh Ubuntu Server (the release behind `ubuntu-latest` is recommended, and `doctor` warns when it differs) that you can reach with `ssh <host>` as a user who may use `sudo`;
- on your workstation (Linux or macOS), the GitHub CLI `gh`, signed in as someone who administers the repositories;
- private repositories (public ones are never served).

**1. Install runyard on your workstation.** The script downloads the latest release and checks it against the release's `SHA256SUMS`; no Rust is needed.

```sh
curl -fsSL https://raw.githubusercontent.com/yamanori99/runyard/main/install.sh | RUNYARD_REPO=yamanori99/runyard sh
```

**2. Prepare each host.** `init` sets up key login, installs what runners need and finishes with a health check (`doctor`). It asks for the host user's password at most twice: for `ssh-copy-id` if key login is not set up yet, and for `sudo`.

```sh
runyard init --host <host>
```

**3. Declare what each host serves.** Keep the declaration in a private repository of your own, cloned to `~/.config/runyard`:

```toml
# ~/.config/runyard/fleet.toml
[hosts.<host>]

[[repo]]
name = "<owner>/<repo>"
```

Then let runyard show its plan, and apply it:

```sh
runyard sync    # shows what would change, asks once, then registers the runners and sets CI_RUNS_ON
```

**4. Point the workflow at the variable.** Replace `runs-on: ubuntu-latest` with:

```yaml
runs-on: ${{ fromJSON((github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name != github.repository) && '"ubuntu-latest"' || vars.CI_RUNS_ON || '"ubuntu-latest"') }}
```

Jobs now run on your hosts while the variable `CI_RUNS_ON` is set, and on GitHub-hosted runners otherwise. Pull requests from forks always run on GitHub. A complete example is in [templates/workflows/julia-ci.yml](templates/workflows/julia-ci.yml).

**5. Check.** `runyard status --host <host>` shows what every runner is doing; `runyard doctor --host <host>` checks the host.

More: the declaration file and its options ([docs/sync.md](docs/sync.md)), all commands ([docs/cli.md](docs/cli.md)).

## Workflows

Most workflows run unchanged. A few things differ from GitHub-hosted runners:

- **Toolchains come from `setup-*` actions** (`julia-actions/setup-julia`, `actions/setup-python`, `dtolnay/rust-toolchain`, ...). The host has only basic tools and `gh` preinstalled.
- **Nothing is cached between jobs.** The home directory, the tool cache and the work area are emptied at the start and the end of every job. Use workflow caches (`actions/cache`, `julia-actions/cache`) for speed, as on GitHub ([docs/caching.md](docs/caching.md)).
- **There is no `sudo`.** A package a job needs is added to the host's package list instead.
- **A job's name cannot say where it runs.** GitHub evaluates the name before a runner is chosen, so a name such as `test - ubuntu-latest` (often from a matrix) stays the same on your hosts. Name jobs after what they do, such as the Julia version; the job's page shows the runner, and the first lines of its log say it is self-hosted, with the host's OS.

Side by side:

| | GitHub-hosted (`ubuntu-latest`) | runyard host |
|---|---|---|
| OS | the Ubuntu release behind `ubuntu-latest` | what the host's administrator installed; the same release is recommended |
| Machine | a fresh virtual machine per job | the same machine is reused; all job state is removed at the start and end of each job ([design](docs/design.md), 2.2) |
| `sudo` | available without a password | not available: add the packages a job needs to the host's package list instead |
| Preinstalled tools | many (toolchains, Docker, browsers, ...) | basic tools and `gh` only; toolchains come from `setup-*` actions |
| Caches | the tool cache holds some toolchains; language caches are restored from workflow caches | empty at the start of every job; workflow caches work the same way |
| Concurrency | practically unlimited | at most `max-concurrent-jobs` jobs per host; further jobs wait on GitHub (or go to another host), not on the host |
| CPU and memory | a fixed size per job, set by GitHub's runner type | the host's own, shared by the jobs that run at once ([Resources per job](#resources-per-job)) |
| Forks and public repositories | run | never run on your hosts |

## Architecture

Each repository gets a few runners on each host, each with its own Unix user. A host lets only a limited number of jobs run at once (`max-concurrent-jobs`): that many runners are online on GitHub, and the others wait offline. A resident process, `runyard-master`, decides which runners are online, giving the seats to the repositories whose jobs are waiting, and shares memory between the running jobs. How a job reaches a host is shown at the top of this page.

On a host with two seats and n runners of one repository, two of them online (one running a job, one waiting for one), this is what runs. There is one `Runner.Listener` for each runner that holds a seat, so at most as many as the host has seats (`max-concurrent-jobs`). Lines drawn with `┊` are not processes: a runner on standby has none, so a process viewer (`ps -ef --forest`, `top`, `systemd-cgls`) does not show it; `runyard status` does.

```
systemd
├─ runyard-master                      resident (runyard-master.service): gives the seats,
│  │                                   checks that jobs cannot reach the LAN, shares memory
│  ┊ standby: owner.repo.3 … .n        not processes: runners offline on GitHub, waiting for
│  ┊                                   a seat; runyard-master starts one when a seat frees
├─ runyard-wreck                       every 2 minutes, for a moment (runyard-wreck.timer): starts
│                                      what an interrupted update or a crash left stopped
├─ Runner.Listener                     one per runner holding a seat, resident while it holds it
│  │                                   (runyard-runner@owner.repo.1.service)
│  └─ Runner.Worker                    one job, from its start to its end
│     ├─ runyard-clerk job-started     for a moment: refuses what may not run, cleans
│     ├─ bash, julia, cargo, ...       the steps of the job
│     └─ runyard-clerk job-completed   for a moment: cleans
└─ Runner.Listener                     the second seat's runner, online and waiting for a job
                                       (runyard-runner@owner.repo.2.service)
```

`runyard-master`, `runyard-wreck` and `runyard-clerk` are the one `runyard` program under the names of their roles. The design and its reasons are in [docs/design.md](docs/design.md).

### Resources per job

The host decides what each job may use; a workflow asks for nothing and cannot take more. The drawing shows a host with four seats: two runners are running jobs, two are online and waiting for one.

<p align="center"><a href="docs/images/sharing.svg"><img src="docs/images/sharing.svg" width="100%" alt="Seats held by runners of three repositories, memory shares with one job borrowing from the share of a runner without a job, CPU and disk I/O shared by weight, and the free disk space a host keeps"></a></p>

- **Seats.** At most `max-concurrent-jobs` jobs run at once. Each repository has one runner per seat, and only a runner holding a seat is online on GitHub; the others are on standby, with no process. `runyard-master` gives a free seat to a repository whose jobs are waiting (with a read-only token; without one, the runners take turns). A runner with a job keeps its seat until the job ends.
- **Memory.** The host keeps a reserve for the OS, the runners' listeners and runyard, and divides the rest into one share per seat. `runyard-master` keeps to four rules:
  1. *Admission.* A runner goes online only if what the running jobs are known to need (from their past runs) and what the queued job it may take is known to need (a share at least) fit, and enough memory is free.
  2. *Borrowing.* A job may grow into what the others neither use nor hold as their shares; a runner without a job holds only what it uses.
  3. *Giving back.* When another job needs its share, a job beyond its share is slowed until it is back within it. It is not stopped.
  4. *Stopping.* Only if memory is nearly used up and a job within its share keeps waiting for it, the job furthest beyond its share is stopped, with the reason in its log. A job within its share is never stopped.
- **CPU and disk I/O** are shared by equal weight, with no cap: a job alone may use the whole host. While two or more jobs keep waiting for CPU, no further job is started until they wait less. Tools that start one thread per CPU (Julia, OpenBLAS, Rayon, ...) get a default of the job's part of the CPUs; a value set in the workflow wins.
- **Disk space.** Below `min-free-gib` free, no runner goes online, and a job that gets through is refused with the reason. What a job wrote is removed after it.

Details, with the numbers runyard uses, are in [docs/cli.md](docs/cli.md) ("What a job gets").

What a runner costs in each state of the figure:

| State | GitHub minutes | Job time | On the host |
|---|---|---|---|
| running a job | none: GitHub does not bill self-hosted runners (its billing documentation, checked December 2026) | the job's `timeout-minutes` runs from when the runner takes the job; GitHub's limit for a self-hosted job is 5 days | the job's processes, within its seat and its memory share |
| online, waiting for a job | none | none: no job is running | one `Runner.Listener` process waiting on GitHub; it holds a seat, and its memory share stays reserved for the job it may get, though running jobs may borrow it meanwhile |
| standby | none | none: a queued job waits on GitHub, where nothing counts against its timeout (GitHub cancels a job that waits more than 24 hours) | nothing: its service is stopped |

GitHub announced a per-minute charge for self-hosted runners in private repositories for 2026 and then postponed it; see [its billing documentation](https://docs.github.com/en/billing/concepts/product-billing/github-actions) for the current terms.

## Operation

- `runyard status` and `runyard doctor` (with `--host <host>`) show and check the hosts.
- `runyard sync` is the one command for changes: it shows a plan, asks once, and ends with one line that says whether everything is as declared and, if not, what to type next.
- `runyard update` installs the latest release on your workstation. Each host installs new releases of runyard itself (or development builds, if set to follow them), checked and between jobs, in its nightly maintenance window; `runyard sync --now` has it look at once.
- Each host installs OS updates once a night, between jobs, and reboots only when an update needs it.
- While your hosts are down, jobs wait on GitHub. Delete `CI_RUNS_ON` to send them to GitHub-hosted runners.

## Limitations

- The job hooks run as the job's own user, so they keep jobs apart from each other and from the host, not from a malicious workflow. Serve only repositories you trust.
- Self-hosted runners cost nothing on GitHub's side, but the machines and their electricity are yours.
- What has been checked on a real host, and what only against stand-ins, is listed in [docs/failure-modes.md](docs/failure-modes.md).

## Development

runyard is a Rust workspace; `cargo test` drives the built program against stand-ins of `systemctl`, `gh` and the like ([docs/testing.md](docs/testing.md)).

```sh
cargo fmt --check && cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace     # also drives the built program against stand-ins (testkit)
shellcheck -x host/*.sh install.sh
actionlint .github/workflows/*.yml templates/workflows/*.yml
cargo xtask check-public --worktree # secrets and site-specific values (Gitleaks)
cargo xtask systemd-test            # the real systemd 259 in a container (needs Docker)
```

<details>
<summary>Repository layout</summary>

```
src/                  the program (Rust): the command, the hooks, updates, maintenance, sync
  host/                 what runs on the host (bootstrap, drain, releases, hooks, seats, runyard-master, OS maintenance, sync job)
host/                 files for the host; the program embeds them
  install-cli.sh        stage 0: checks and stages a delivered release (or builds from the checkout) (root)
  bootstrap.sh          stage 0, then `runyard host bootstrap` (root)
  run-update.sh         stage 0, then `runyard host update`: the update, detached from the session (root)
  runyard.conf          default settings (installed once; change them with `runyard config` or `sync`)
  packages.txt          packages installed with apt
  runner.lock           the lowest runner version and its SHA-256 (newer ones: runner-follow)
  conf/                 apt and needrestart settings (no automatic reboot by unattended-upgrades)
  systemd/              timers, services and the runner unit template
runyard-scheduler/                the scheduler's decisions as pure functions (who holds the seats, what a job may use); no I/O
templates/            workflow templates to copy into your repositories
docs/                 the command, sync, design, failure modes, caching, testing
tests/                tests that drive the built program against stand-ins; systemd/ for the real-systemd test
testkit/              the stand-ins (one program, `runyard-fake`) and helpers of the tests
xtask/                `cargo xtask`: check-public, systemd-test
install.sh            installs a release binary after checking its SHA-256
```

</details>

## License and security

runyard is licensed under the MIT License ([LICENSE](LICENSE)). Releases and their changes are listed in [CHANGELOG.md](CHANGELOG.md).

Please report security problems privately through GitHub's "Report a vulnerability" on this repository's Security tab, not in a public issue.
