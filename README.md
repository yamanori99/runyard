# runyard

[![Release](https://img.shields.io/github/v/release/yamanori99/runyard?style=flat-square&color=blue&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases/latest)
[![Development build](https://img.shields.io/github/v/release/yamanori99/runyard?include_prereleases&sort=date&filter=*-DEV.*&display_name=release&style=flat-square&color=blue&label=dev&logo=github&logoColor=white)](https://github.com/yamanori99/runyard/releases?q=prerelease%3Atrue&expanded=true)
[![CI](https://img.shields.io/github/actions/workflow/status/yamanori99/runyard/lint.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=white)](https://github.com/yamanori99/runyard/actions/workflows/lint.yml)
[![Coverage](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/yamanori99/runyard/badges/coverage.json&style=flat-square)](https://github.com/yamanori99/runyard/actions/workflows/coverage.yml)
[![License: MIT](https://img.shields.io/github/license/yamanori99/runyard?style=flat-square&logo=opensourceinitiative&logoColor=white)](LICENSE)
[![Rust v1.100+](https://img.shields.io/badge/rust-v1.100%2B-DEA584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)

runyard runs self-hosted GitHub Actions runners on bare-metal Linux machines of your own, with no virtual machines, containers or Kubernetes, so that the CI of **your private repositories** can run there with the workflows you already have for GitHub-hosted runners.

> [!CAUTION]
> - Experimental, by one person for their own machines; 0.x versions may break compatibility.
> - For research and development: the CI of your own private repositories, not production infrastructure. Public repositories and pull requests from forks never run on these runners.
> - For hosts that someone keeps up to date, not for long unattended operation: a host left alone for weeks may need `runyard sync` to catch up.
> - For hosts given to runyard alone: what else runs on a host shares its memory with the jobs and is not waited for before a nightly reboot ([docs/hosts.md](docs/hosts.md#a-host-for-runyard-alone)).
> - It runs as root on its hosts, and jobs run on the host itself in a systemd sandbox, not in a virtual machine. Some failure modes are tested only in containers ([docs/design.md](docs/design.md#not-verified-on-a-real-host)).
> - Language-agnostic, but tested mainly with CI jobs for Julia, Rust, Python and Lean: problems seen only with other toolchains may take longer to fix.

<p align="center"><a href="docs/images/overview.svg"><img src="docs/images/overview.svg" width="100%" alt="Your workstation, GitHub and runner hosts 1 to n, with the steps 0 to 4 listed below; arrows point where things go"></a></p>

0. **Install** runyard on your workstation (the machine you work at) from its GitHub releases (checked before it is installed).
1. **`runyard init`** prepares each host over SSH.
2. **Declare** hosts and repositories in `runyard.toml`, ideally in a private repository of your own.
3. **`runyard sync`** reads the declaration on your workstation, checks with `git fetch` that it is that repository's latest (a checkout that is only behind is brought forward; one with changes of its own stops the sync), and makes the hosts match it over SSH; hosts never read the repository. Through `gh` it registers their runners with your repositories and sets `CI_RUNS_ON`. Your admin rights stay on your workstation; a host holds at most a read-only token.
4. **Each host works on its own.** `runyard-scout` asks GitHub which jobs wait, the runners take them and send back their logs and results, and the host installs new runyard builds from the releases in its maintenance window. All of it connects out to GitHub; a host needs no open port.

Once that is done, this is what happens each time you push:

<p align="center"><a href="docs/images/job-flow.svg"><img src="docs/images/job-flow.svg" width="100%" alt="How a job reaches a host, in the five steps listed below"></a></p>

1. You push (a pull request from a fork always runs on GitHub-hosted runners).
2. GitHub queues the job for the labels in `CI_RUNS_ON`. `runyard-scout` gets the queue with a read-only token, and `runyard-master` gives the host's seats by it (a seat is a place for one job; a host has `max-concurrent-jobs` of them). Without a token, the runners take turns.
3. `runyard-master` gives a free seat to a runner of that repository, which comes online.
4. The runner gets the job from GitHub and runs it; `runyard-clerk` checks it first and cleans up after.
5. The log and the result appear on GitHub, as for a GitHub-hosted runner.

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

3. Declare what each host serves, in `~/.config/runyard/runyard.toml` (keep it in a private repository of your own; [docs/sync.md](docs/sync.md) has every option):

   ```toml
   [hosts.<host>]
   serve = ["<owner>/<repo>"]
   ```

4. Apply it. `sync` shows the plan, asks once, registers the runners and sets the repository variable `CI_RUNS_ON`:

   ```sh
   runyard sync
   ```

5. In each workflow, replace `runs-on: ubuntu-latest` with:

   ```yaml
   runs-on: ${{ fromJSON((github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name != github.repository) && '"ubuntu-latest"' || vars.CI_RUNS_ON || '"ubuntu-latest"') }}
   ```

Jobs then run on your hosts while `CI_RUNS_ON` is set, and on GitHub otherwise; pull requests from forks always run on GitHub. Delete the variable and every job goes back to GitHub-hosted runners. Workflow examples are in [templates/workflows/](templates/workflows/).

## Workflows on these runners

Most workflows run unchanged. What differs from `ubuntu-latest`:

| | GitHub-hosted (`ubuntu-latest`) | runyard host |
|---|---|---|
| OS | the Ubuntu release behind `ubuntu-latest` | what the host's administrator installed; the same release is recommended |
| Machine | a fresh virtual machine per job | the same machine, put back to a clean state before and after each job ([docs/hosts.md](docs/hosts.md#between-jobs)) |
| Toolchains | many preinstalled | basic tools and `gh` only; toolchains come from `setup-*` actions (`julia-actions/setup-julia`, `actions/setup-python`, `dtolnay/rust-toolchain`, ...) |
| Caches | the tool cache holds some toolchains | empty at the start of every job; workflow caches (`actions/cache`, `julia-actions/cache`) work as on GitHub |
| `sudo` | available without a password | not available: add the packages a job needs to the host's package list |
| Concurrency | practically unlimited | at most `max-concurrent-jobs` jobs per host; further jobs wait on GitHub, not on the host |
| CPU and memory | a fixed size per job | the host's own, shared by the jobs that run at once ([docs/hosts.md](docs/hosts.md#seats-and-resources)) |
| Network | the internet | the internet, not the LAN ([docs/hosts.md](docs/hosts.md#network)) |
| Forks and public repositories | run | never run on your hosts |

A job's name cannot say where it runs: GitHub evaluates the name before a runner is chosen, so a name such as `test - ubuntu-latest` (often from a matrix) stays as it is. Name jobs after what they do; the first lines of a job's log say that it runs self-hosted, on which OS.

## Keep your repositories private

A repository with runners on your hosts must stay private, also after it stops using them: its run logs name your hosts and their paths, and anyone who can open a pull request in a public repository could run code there. runyard refuses public repositories. When one it serves becomes public, its runners stop and are emptied at once, its jobs are refused, and `status`, `doctor` and `sync` say so; before a repository leaves the declaration, `sync` says what to do first (delete its workflow runs).

To make one public after all, take it off your hosts first: remove it from `runyard.toml` and run `runyard sync`. Sync deletes its variable `CI_RUNS_ON` first, so its new jobs go to GitHub-hosted runners, then removes its runners as soon as they are idle. Then delete its workflow runs (`gh run list -R <owner>/<repo>`, `gh run delete`), remove the badge, and make it public.

## Day to day

- `runyard status` and `runyard doctor` (with `--host <host>`) show and check the hosts.
- `runyard sync` is the one command that changes hosts: it shows a plan, asks once, and ends with one line that says whether everything is as declared and, if not, what to type next. A runyard you built yourself (`cargo build`) only shows the plan: it changes no host unless you pass `--allow-local-build`.
- `runyard update` installs the latest release on your workstation, and nothing else. Each host follows its channel by itself in its nightly maintenance window, and `runyard sync` brings it to the build your declaration names.
- When GitHub cancels a job as "not acquired by Runner", or a runner's stop cuts one off, `status` names it for a day: re-run it on GitHub ([docs/hosts.md](docs/hosts.md#jobs-that-need-a-re-run)).
- While your hosts are down, jobs wait on GitHub. Delete `CI_RUNS_ON` to send them to GitHub-hosted runners.
- Exit codes: 0 done, or all is well; 1 something was found wrong (a `doctor` failure, a `sync` that ends with ✗); 2 the command could not run (its arguments, a file, SSH, GitHub); 3 not now: a runner was busy (`remove --idle-only`) or a person has to change something first (`host check-upgrade`).

## Further reading

- [docs/sync.md](docs/sync.md): the declaration file, every setting, and what `sync` changes.
- [docs/hosts.md](docs/hosts.md): what runs on a host, how jobs share it, what they may reach, how a host stays clean and up to date.
- [docs/design.md](docs/design.md): the principles and the reasons behind the decisions, and what is not verified on a real host.
- [docs/development.md](docs/development.md): building, testing and the layout of the code.
- [CHANGELOG.md](CHANGELOG.md): releases and their changes.

## License and security

runyard is licensed under the MIT License ([LICENSE](LICENSE)). It started in a small research group whose office desktops had fallen out of use; it is maintained by one person for their own machines.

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
