# runyard

[![Release](https://img.shields.io/github/v/release/yamanori99/runyard?style=flat-square&color=blue&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases/latest)
[![Development build](https://img.shields.io/github/v/release/yamanori99/runyard?include_prereleases&sort=date&filter=*-DEV.*&display_name=release&style=flat-square&color=blue&label=dev&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases?q=prerelease%3Atrue&expanded=true)
[![CI](https://img.shields.io/github/actions/workflow/status/yamanori99/runyard/lint.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=white)](https://github.com/yamanori99/runyard/actions/workflows/lint.yml)
[![Coverage](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/yamanori99/runyard/badges/coverage.json&style=flat-square)](https://github.com/yamanori99/runyard/actions/workflows/lint.yml)
[![License: MIT](https://img.shields.io/github/license/yamanori99/runyard?style=flat-square&logo=opensourceinitiative&logoColor=white)](LICENSE)
[![Rust v1.100+](https://img.shields.io/badge/rust-v1.100%2B-DEA584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)

runyard runs self-hosted GitHub Actions runners on your own Linux machines, so that the CI of **your private repositories** can run there with the workflows you already have for GitHub-hosted runners.

> [!CAUTION]
> - Experimental, by one person for their own machines; 0.x versions may break compatibility.
> - For research and development: the CI of your own private repositories, not production infrastructure. Public repositories and pull requests from forks never run on these runners.
> - For hosts that someone keeps up to date, not for long unattended operation: a host left alone for weeks may need `runyard sync` to catch up.
> - It runs as root on its hosts, and jobs run on the host itself in a systemd sandbox, not in a virtual machine. Some failure modes are tested only in containers ([docs/design.md](docs/design.md#not-verified-on-a-real-host)).
> - Language-agnostic, but tested mainly with CI jobs for Julia, Rust, Python and Lean: problems seen only with other toolchains may take longer to fix.

<p align="center"><a href="docs/images/overview.svg"><img src="docs/images/overview.svg" width="100%" alt="Your workstation, GitHub and runner hosts 1 to n, with the steps 0 to 4 listed below; arrows point where things go"></a></p>

0. **Install** runyard on your workstation (the machine you work at) from its GitHub releases (checked before it is installed).
1. **`runyard init`** prepares each host over SSH.
2. **Declare** hosts and repositories in `runyard.toml`, ideally in a private repository of your own.
3. **`runyard sync`** reads the declaration on your workstation, checks with `git fetch` that it is that repository's latest (it pulls nothing and stops if you are behind), and makes the hosts match it over SSH; hosts never read the repository, and through `gh` registers their runners with your repositories and sets `CI_RUNS_ON`. Your admin rights stay on your workstation; a host holds at most a read-only token.
4. **Each host works on its own.** `runyard-scout` asks GitHub which jobs wait, the runners take them and send back their logs and results, and the host installs new runyard builds from the releases in its maintenance window. All of it connects out to GitHub; a host needs no open port.

Once that is done, this is what happens each time you push:

<p align="center"><a href="docs/images/job-flow.svg"><img src="docs/images/job-flow.svg" width="100%" alt="How a job reaches a host, in the five steps listed below"></a></p>

1. You push (a pull request from a fork always runs on GitHub-hosted runners).
2. GitHub queues the job for the labels in `CI_RUNS_ON`. `runyard-scout` gets the queue with a read-only token and `runyard-master` gives the seats by it; without one, the runners take turns.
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

You need Ubuntu Server machines that you reach with `ssh <host>` and may use `sudo` on, the GitHub CLI `gh` signed in on your workstation (Linux or macOS), and private repositories.

1. Install runyard on your workstation (the latest release, checked against its `SHA256SUMS` and its build provenance, which `gh` verifies):

   ```sh
   curl -fsSL https://raw.githubusercontent.com/yamanori99/runyard/main/install.sh | RUNYARD_REPO=yamanori99/runyard sh
   ```

2. Set up each host (key login, what runners need, then `doctor`):

   ```sh
   runyard init --host <host>
   ```

3. Declare what each host serves, in `~/.config/runyard/runyard.toml` (keep it in a private repository of your own):

   ```toml
   [hosts.<host>]
   serve = ["<owner>/<repo>"]
   ```

4. Apply it. `sync` shows the plan, asks once, registers the runners and sets the variable `CI_RUNS_ON`:

   ```sh
   runyard sync
   ```

5. In each workflow, replace `runs-on: ubuntu-latest` with:

   ```yaml
   runs-on: ${{ fromJSON((github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name != github.repository) && '"ubuntu-latest"' || vars.CI_RUNS_ON || '"ubuntu-latest"') }}
   ```

Jobs then run on your hosts while `CI_RUNS_ON` is set, and on GitHub otherwise; pull requests from forks always run on GitHub. `runyard status` and `runyard doctor` show and check a host (`--host <host>`). The declaration's options are in [docs/sync.md](docs/sync.md), workflow examples in [templates/workflows/](templates/workflows/).

## Workflows

Most workflows run unchanged. A few things differ from GitHub-hosted runners:

- **Toolchains come from `setup-*` actions** (`julia-actions/setup-julia`, `actions/setup-python`, `dtolnay/rust-toolchain`, ...). The host has only basic tools and `gh` preinstalled.
- **Nothing is cached between jobs.** The home directory, the tool cache and the work area are emptied at the start and the end of every job. Use workflow caches (`actions/cache`, `julia-actions/cache`) for speed, as on GitHub.
- **There is no `sudo`.** A package a job needs is added to the host's package list instead.
- **A job's name cannot say where it runs.** GitHub evaluates the name before a runner is chosen, so a name such as `test - ubuntu-latest` (often from a matrix) stays the same on your hosts. Name jobs after what they do, such as the Julia version; the job's page shows the runner, and the first lines of its log say it is self-hosted, with the host's OS.

Side by side:

| | GitHub-hosted (`ubuntu-latest`) | runyard host |
|---|---|---|
| OS | the Ubuntu release behind `ubuntu-latest` | what the host's administrator installed; the same release is recommended |
| Machine | a fresh virtual machine per job | the same machine is reused; all job state is removed at the start and end of each job ([design](docs/design.md)) |
| `sudo` | available without a password | not available: add the packages a job needs to the host's package list instead |
| Preinstalled tools | many (toolchains, Docker, browsers, ...) | basic tools and `gh` only; toolchains come from `setup-*` actions |
| Caches | the tool cache holds some toolchains; language caches are restored from workflow caches | empty at the start of every job; workflow caches work the same way |
| Concurrency | practically unlimited | at most `max-concurrent-jobs` jobs per host; further jobs wait on GitHub (or go to another host), not on the host |
| CPU and memory | a fixed size per job, set by GitHub's runner type | the host's own, shared by the jobs that run at once ([Resources per job](#resources-per-job)) |
| Forks and public repositories | run | never run on your hosts |

## Keep your repositories private

A repository with runners on your hosts must stay private, also after it stops using them: its run logs name your hosts and their paths, and anyone who can open a pull request in a public repository could run code there. runyard refuses public repositories, warns in `runyard doctor` and `runyard sync` when one it served has become public, and says before a repository leaves the declaration what to do first (delete its workflow runs).

To make one public after all, take it off your hosts first: remove it from `runyard.toml` and run `runyard sync`. Sync deletes its variable `CI_RUNS_ON` first, so its new jobs go to GitHub-hosted runners (the `runs-on` line above falls back to `ubuntu-latest`), then removes its runners as soon as they are idle. Then delete its workflow runs (`gh run list -R <owner>/<repo>`, `gh run delete`), remove the badge, and make it public.

A badge in the repository's README says the same to its readers, so that nobody has to write it down. `runyard sync` shows the line to paste, in the style of the README's other shields.io badges, and until it is there the repository's jobs show a warning (they still run).

| Style | Badge |
|---|---|
| `flat` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `flat-square` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat-square&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `plastic` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=plastic&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `for-the-badge` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=for-the-badge&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `social` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=social&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0iYmxhY2siIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |

```markdown
[![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D)](https://github.com/yamanori99/runyard#keep-your-repositories-private)
```

```html
<a href="https://github.com/yamanori99/runyard#keep-your-repositories-private"><img alt="runyard CI: Do not publish" src="https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D"></a>
```

## Architecture

Each repository gets a few runners on each host, each with its own Unix user. A host lets only a limited number of jobs run at once (`max-concurrent-jobs`): that many runners are online on GitHub, and the others wait offline. A resident process, `runyard-master`, decides which runners are online, giving the seats to the repositories whose jobs are waiting, and shares memory between the running jobs. How a job reaches a host is shown at the top of this page.

On a host with two seats and n runners of one repository, two of them online (one running a job, one waiting for one), this is what runs. There is one `Runner.Listener` for each runner that holds a seat, so at most as many as the host has seats (`max-concurrent-jobs`). Lines drawn with `┊` are not processes: a runner on standby has none, so a process viewer (`ps -ef --forest`, `top`, `systemd-cgls`) does not show it; `runyard status` does.

```
systemd
├─ runyard-master                      resident (runyard-master.service): gives the seats,
│  │                                   shares memory; holds no token
│  ┊ standby: owner.repo.3 … .n        not processes: runners offline on GitHub, waiting for
│  ┊                                   a seat; runyard-master starts one when a seat frees
├─ runyard-scout                       resident (runyard-scout.service), as a user of its own:
│                                      asks GitHub which jobs wait
├─ runyard-observe                     resident (runyard-observe.service): looks at the jobs,
│                                      memory, CPU and disk; keeps what each job used
├─ runyard-probe                       for a moment when due (runyard-probe.timer): checks
│                                      that jobs cannot reach the LAN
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

`runyard-master`, `runyard-scout`, `runyard-observe`, `runyard-probe`, `runyard-wreck` and `runyard-clerk` are the one `runyard` program under the names of their roles. The design and its reasons are in [docs/design.md](docs/design.md).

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
- `runyard update` installs the latest release on your workstation, and nothing else. `runyard sync` installs on each host the build of runyard your declaration names (`channel`, or a pinned `version`), checked and between jobs; between syncs, a host installs new builds of its channel in its nightly maintenance window.
- Each host installs OS updates once a night, between jobs, and reboots only when an update needs it.
- While your hosts are down, jobs wait on GitHub. Delete `CI_RUNS_ON` to send them to GitHub-hosted runners.
- Exit codes: 0 done, or all is well; 1 something was found wrong (a `doctor` failure, a `sync` that ends with ✗); 2 the command could not run (its arguments, a file, SSH, GitHub); 3 not now: a runner was busy (`remove --idle-only`) or a person has to change something first (`host check-upgrade`).

## Limitations

- The job hooks run as the job's own user, so they keep jobs apart from each other and from the host, not from a malicious workflow. Serve only repositories you trust.
- Self-hosted runners cost nothing on GitHub's side, but the machines and their electricity are yours.
- Some behaviour has been checked only against stand-ins and in containers, not on a real host ([docs/design.md](docs/design.md#not-verified-on-a-real-host)).

## Development

runyard is a Rust workspace; `cargo test` drives the built program against stand-ins of `systemctl`, `gh` and the like ([docs/testing.md](docs/testing.md)). It builds on Linux and macOS. On Windows, work in WSL2: the program uses Unix-only APIs, and the hosts it manages are Linux.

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
src/cli/              the commands run on your workstation
src/host/             what runs on a host: master (seats), update, clerk (hooks), runner, observe
scheduler/            the scheduler's decisions as pure functions; no I/O
host/                 files for the host (units, default settings, packages); the program embeds them
templates/workflows/  workflow examples
docs/                 design, sync, testing
tests/, testkit/      tests that drive the built program against stand-ins
xtask/                `cargo xtask`: check-public, systemd-test
```

</details>

## License and security

runyard is licensed under the MIT License ([LICENSE](LICENSE)). Releases and their changes are listed in [CHANGELOG.md](CHANGELOG.md).

Please report security problems privately through GitHub's "Report a vulnerability" on this repository's Security tab, not in a public issue.
