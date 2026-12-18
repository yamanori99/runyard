# runyard

[![Release](https://img.shields.io/github/v/release/yamanori99/runyard?style=flat-square&color=blue&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases/latest)
[![Development build](https://img.shields.io/github/v/release/yamanori99/runyard?include_prereleases&sort=date&filter=*-DEV.*&display_name=release&style=flat-square&color=blue&label=dev&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases?q=prerelease%3Atrue&expanded=true)
[![CI](https://img.shields.io/github/actions/workflow/status/yamanori99/runyard/lint.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=white)](https://github.com/yamanori99/runyard/actions/workflows/lint.yml)
[![Coverage](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/yamanori99/runyard/badges/coverage.json&style=flat-square)](https://github.com/yamanori99/runyard/actions/workflows/coverage.yml)
[![License: MIT](https://img.shields.io/github/license/yamanori99/runyard?style=flat-square&logo=opensourceinitiative&logoColor=white)](LICENSE)
[![Rust v1.100+](https://img.shields.io/badge/rust-v1.100%2B-DEA584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)

runyard runs self-hosted GitHub Actions runners on Linux machines that you own. Jobs run directly on the machine, not in a virtual machine, a container or Kubernetes.

It is made for the CI of **your private repositories**. The workflows you already have for GitHub-hosted runners run there with one change, to `runs-on`.

> [!CAUTION]
> runyard is experimental. One person wrote it for their own machines, and a 0.x release may break compatibility.
>
> - **Private repositories only.** Public repositories and pull requests from forks never run on your hosts.
> - **Jobs run on the host itself.** runyard runs as root, and each job runs in a systemd sandbox, not in a virtual machine. Some failures have been tested only in containers, not on a real host ([docs/design.md](docs/design.md#not-verified-on-a-real-host)).
> - **Give each host to runyard alone.** Other programs on a host share its memory with the jobs, and the daily OS update may reboot the host without waiting for them ([docs/hosts.md](docs/hosts.md#a-host-for-runyard-alone)).
> - **Keep hosts on.** A host updates itself once a day, in its maintenance window. A host that was off or offline for more than 2 days takes no job until its next window or until you run `runyard sync`.
> - **Several hosts are new.** runyard ran on a single host for most of its life. Two hosts that share the same repositories have run together for a short time only.
> - **Used mainly with Julia and Python.** runyard does not depend on the language, but its day-to-day use has been CI for Julia and Python. Problems seen only with other toolchains may take longer to fix. The workflow examples for Julia, Python, Rust and Lean in this repository were checked with actionlint only, not run on a host.
> - **Known issue.** When many jobs are queued at once, GitHub sometimes cancels one as "not acquired". `runyard status` names it, so that you can re-run it.

## How it works

<p align="center"><a href="docs/images/overview.svg"><img src="docs/images/overview.svg" width="100%" alt="Your workstation, GitHub and runner hosts 1 to n, with the steps 0 to 4 listed below; arrows point where things go"></a></p>

0. **Install** runyard on your workstation, the machine you work at. The installer checks the release before it installs it.
1. **`runyard init`** prepares each host over SSH.
2. **Declare** your hosts and repositories in `runyard.toml`. Keep this file in a private repository of your own.
3. **`runyard sync`** makes the hosts match the file, over SSH. It registers the runners with your repositories and sets the repository variable `CI_RUNS_ON`.
4. **Each host then works on its own.** It asks GitHub for queued jobs, runs them, and installs new runyard releases in its daily maintenance window.

Your admin rights on GitHub stay on your workstation. A host holds at most a read-only token. It only connects out to GitHub, so it needs no open port, and it never reads your configuration repository.

Each time you push:

<p align="center"><a href="docs/images/job-flow.svg"><img src="docs/images/job-flow.svg" width="100%" alt="How a job reaches a host, in the five steps listed below"></a></p>

1. You push. (A pull request from a fork always runs on GitHub-hosted runners.)
2. GitHub queues the job for the labels in `CI_RUNS_ON`. On the host, `runyard-scout` sees the queue with its read-only token. Without a token, the runners take turns.
3. `runyard-master` gives a free seat to a runner of that repository, and the runner comes online. A seat is a place for one job. A host has `max-concurrent-jobs` seats.
4. The runner takes the job and runs it. `runyard-clerk` checks the job before it starts and cleans up after it.
5. The log and the result appear on GitHub, as with a GitHub-hosted runner.

## Getting started

You need:

- **Hosts:** machines with Ubuntu Server 26.04 (x86-64) that you reach with `ssh <host>` and may use `sudo` on. Install each from the installer, with a host name of its own. Do not copy one host's disk to another.
- **A workstation:** macOS (Apple silicon) or Linux (x86-64), with the GitHub CLI `gh` signed in.
- **Private repositories** on GitHub.

Then:

1. Install runyard on your workstation. The script takes the latest release and checks it against its `SHA256SUMS` and its build provenance (with `gh`):

   ```sh
   curl -fsSL https://raw.githubusercontent.com/yamanori99/runyard/main/install.sh | RUNYARD_REPO=yamanori99/runyard sh
   ```

2. Set up each host. This sets up key login, installs what runners need, and runs `doctor` ([docs/hosts.md](docs/hosts.md#setting-up-a-host) says what it expects and changes):

   ```sh
   runyard init --host <host>
   ```

3. Declare what each host serves, in `~/.config/runyard/runyard.toml`. Keep the file in a private repository of your own. Every option is in [docs/sync.md](docs/sync.md).

   ```toml
   [hosts.<host>]
   serve = ["<owner>/<repo>"]
   ```

4. Apply it. `sync` shows the plan and asks once. Then it registers the runners and sets `CI_RUNS_ON`:

   ```sh
   runyard sync
   ```

5. Give each host a read token ([docs/sync.md](docs/sync.md#read-tokens)). With it the host sees which jobs are queued, and installs new releases by itself. `doctor` warns while a host has none:

   ```sh
   runyard token set <owner> --host <host>
   ```

6. In each workflow, replace `runs-on: ubuntu-latest` with:

   ```yaml
   runs-on: ${{ fromJSON((github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name != github.repository) && '"ubuntu-latest"' || vars.CI_RUNS_ON || '"ubuntu-latest"') }}
   ```

Jobs now run on your hosts while `CI_RUNS_ON` is set. Delete the variable, and every job goes back to GitHub-hosted runners. Pull requests from forks always run on GitHub. There are workflow examples in [templates/workflows/](templates/workflows/).

## Workflows on these runners

Most workflows run unchanged. These are the differences from `ubuntu-latest`:

| | GitHub-hosted (`ubuntu-latest`) | runyard host |
|---|---|---|
| OS | the Ubuntu release behind `ubuntu-latest` | Ubuntu Server 26.04; the setup stops on another release |
| Machine | a new virtual machine for each job | the same machine, cleaned before and after each job ([docs/hosts.md](docs/hosts.md#between-jobs)) |
| Toolchains | many are preinstalled | only basic tools and `gh`; use `setup-*` actions (`julia-actions/setup-julia`, `actions/setup-python`, `dtolnay/rust-toolchain`, ...) |
| Caches | some toolchains are in the tool cache | empty at the start of each job; `actions/cache` and `julia-actions/cache` work as on GitHub |
| `sudo` | available | not available; install the apt packages a job needs on the host yourself |
| Jobs at once | practically unlimited | at most `max-concurrent-jobs` per host; the rest wait on GitHub |
| CPU and memory | a fixed size per job | the host's, shared by the jobs that run at once ([docs/hosts.md](docs/hosts.md#seats-and-resources)) |
| Network | the internet | the internet, but not your LAN ([docs/hosts.md](docs/hosts.md#network)) |
| Forks and public repositories | run | never run on your hosts |

A job's name cannot say where it runs. GitHub sets the name before it picks a runner, so a name such as `test - ubuntu-latest` (often from a matrix) stays as it is. Name jobs after what they do. The first lines of a job's log say that it runs self-hosted, and on which OS.

## Keep your repositories private

A repository that uses your hosts must stay private, even after it stops using them. Its run logs name your hosts and their paths. And in a public repository, anyone who can open a pull request could run code on your hosts.

runyard refuses public repositories. `sync` registers no runner for one, and the job hook refuses every job of one. A host with a read token also asks GitHub every 5 minutes whether a repository it serves has become public. If so, the repository's idle runners stop and their files are emptied, and a runner with a job follows when the job ends. `status`, `doctor` and `sync` all say so.

To make a repository public after all:

1. Remove it from `runyard.toml` and run `runyard sync`. Sync first deletes its `CI_RUNS_ON`, so that new jobs go to GitHub-hosted runners, and removes its runners once they are idle.
2. Delete its workflow runs (`gh run list -R <owner>/<repo>`, then `gh run delete`).
3. Remove the badge ([below](#the-keep-private-badge)), and make the repository public.

## Day to day

- `runyard status --host <host>` shows a host, and `runyard doctor --host <host>` checks it. Both look at one host at a time.
- `runyard sync` is how you change hosts. It shows a plan, asks once, and ends with one line: either everything is as declared, or what to type next. A runyard you built yourself (`cargo build`) only shows the plan, unless you pass `--allow-local-build`.
- `runyard update` updates runyard on your workstation only. Each host updates itself in its maintenance window, and `runyard sync` brings it to the version your declaration names.
- If GitHub cancels a job as "not acquired", or a runner's stop cuts a job off, `status` names the job for a day. Re-run it on GitHub ([docs/hosts.md](docs/hosts.md#jobs-that-need-a-re-run)).
- While your hosts are down, jobs wait on GitHub. To run them on GitHub-hosted runners instead, delete `CI_RUNS_ON`.

Exit codes:

| Code | Meaning |
|---|---|
| 0 | done, or all is well |
| 1 | something is wrong (a `doctor` failure, or a `sync` that ends with ✗) |
| 2 | the command could not run (its arguments, a file, SSH or GitHub) |
| 3 | not now: a runner was busy (`remove --idle-only`), or a person has to change something first (`host check-upgrade`) |

## Further reading

- [docs/sync.md](docs/sync.md): the declaration file, every setting, and what `sync` changes.
- [docs/hosts.md](docs/hosts.md): what runs on a host, how jobs share it, what they may reach, and how a host stays clean and up to date.
- [docs/design.md](docs/design.md): the principles, the reasons behind the decisions, and what has not been verified on a real host.
- [docs/development.md](docs/development.md): building, testing and the layout of the code.
- [CHANGELOG.md](CHANGELOG.md): the releases and their changes.

## License and security

runyard is licensed under the MIT License ([LICENSE](LICENSE)). It started in a small research group whose office desktops had fallen out of use. One person maintains it for their own machines.

Please report security problems privately through GitHub's "Report a vulnerability" on this repository's Security tab, not in a public issue.

## The keep-private badge

A badge in each served repository's README says the rule in [Keep your repositories private](#keep-your-repositories-private) to its readers. `runyard sync` shows the line to paste, in the style of the README's other shields.io badges, and `flat` when there are none.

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
