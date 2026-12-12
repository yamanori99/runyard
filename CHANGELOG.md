# Changelog

All notable changes to runyard are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project follows [Semantic Versioning](https://semver.org/) (in 0.x, an incompatible change of the commands, settings or host layout raises the minor version).

## [Unreleased]

### Fixed

- `sync --apply` no longer prints, for each repository it adds, the hint to set `CI_RUNS_ON` by hand: sync sets it itself.

## [0.16.0] - 2026-12-12

### Changed

- **runyard uses its own name everywhere on a host** (breaking). Before, runyard used its earlier name, lab-runner. Paths: `/opt/runyard`, `/etc/runyard/runyard.conf`, `/var/lib/runyard`, `/var/log/runyard`, `/srv/runyard` and `/run/runyard-*`. Units: `runyard-balance.service`, `runyard-recover.timer`, and so on. Settings in the host's file: `RUNYARD_*`. The test variables changed the same way. A host with an installation under the old name is not taken over: `update` stops before it changes anything and points to [docs/migrate-0.16.md](docs/migrate-0.16.md), which takes the runners off, removes the old installation and sets the host up again.

### Removed

- The `lab-runner` command (the same program as `runyard`, under its name before 0.8.0), and the fallback to a checkout at `~/lab-runners` or `$LAB_RUNNERS_DIR`.

### Fixed

- A runner that waits for a seat already has the memory limit of a job, not the limit of the unit file (85 % of the host) until it first takes a seat. The limit was always set before a job could start; the old value only read as if memory were not divided.

## [0.15.0] - 2026-12-12

### Added

- The host divides memory among its job slots and enforces it (issue #6). A runner that takes a seat gets (host memory - reserve) / `max-concurrent-jobs` as `MemoryMax`, 90 % of it as `MemoryHigh`, so a job that needs too much memory is the one that is slowed down and killed, not another job. New setting `memory-per-job`: `auto` (default), a size such as `6G`, or `off`.
- Every runner unit has the same `IOWeight` (as it has the same `CPUWeight`), so that jobs that compete for the disk get even shares.
- The job-started hook prints the job's memory limit into the job's log. The job-completed hook says `OUT OF MEMORY`, with the limit and the remedy, when the kernel killed a process of the job for it.
- Dependabot proposes updates of the Rust dependencies and of the GitHub Actions once a month, one grouped pull request each (`.github/dependabot.yml`).
- `status` and `doctor` show what a job gets (`per job`); `doctor` warns about a share below 2 GiB and about fixed sizes that together exceed the host's memory.

### Changed

- **A job now has a memory limit by default.** Before, each runner could use up to 85 % of the host. A job that needs more than its share fails with the message above: raise `memory-per-job`, lower `max-concurrent-jobs`, or set `memory-per-job off` for the behaviour of before.

## [0.14.1] - 2026-12-12

### Fixed

- `sync --apply` no longer removes a repository's old runners when the runners that replace them could not be added; they are kept, and a later sync removes them once their replacements run. Before, a failed addition could leave a repository with no runner. A host older than 0.14.1 gets these removals only after its update, from the next sync.
- `add` and `start` no longer report a runner as failed when systemd holds its start in the queue (the unit is "inactive (dead)" with an empty journal while, for example, the clock check it is ordered after still runs). They wait up to 120 s while a start is queued, and report a failure only for a unit that is down with no start queued.
- Removing a runner also removes its repository's slice once no runner is in it, and clears systemd's record of the unit when it had failed (`not-found failed` in `systemctl list-units`). Before, these were left until the next update.
- The host's checkout drops the remote branches that no longer exist (`git pull --prune`).
- The tests pass when run by a user other than root, as in CI.

### Changed

- External commands are of two kinds, by type (`src/run.rs`). An interactive one gets your terminal and may ask you something (sudo's password). One whose output runyard reads gets no terminal and no input: ssh runs with `BatchMode=yes`, gh may not prompt, and sudo on the host only as `sudo -n`. So nothing can wait for an answer you cannot see. `tests/process_rules.rs` checks that ssh and gh are started nowhere else.
- `runyard update --host` and `init` show the host's source step as it runs, instead of after it ends. That step no longer runs in a terminal, so nothing in it can wait unseen for input. On a new host, the directory for the checkout is created in a separate step where sudo's password prompt is visible.
- A host gets runyard over HTTPS without your ssh-agent when the source is a public repository; the agent is needed only for an SSH URL.
- When a host's checkout points to another origin, `runyard update --host` now switches it in place as the admin user, keeping the old commit as a branch `before-<time>`. 0.14.0 moved the checkout aside with sudo, which asked for a password in the middle of the output and failed when that prompt timed out.
- The build on a host (`host/install-cli.sh`) no longer floods the update's output with what rustup-init and cargo print; that goes to a log that is shown only when a step fails.

## [0.14.0] - 2026-12-12

First version in this repository. Earlier versions were developed privately; this repository starts without their history.

### Added

- `runyard update --host` moves a host's checkout of another origin aside (`/opt/runyard/src.before-<time>`) and clones the new one, so a host can follow runyard to a new repository.
- `cargo xtask check-public` also reads the denylist from `~/.config/runyard/denylist.txt`.

### Removed

- The compatibility package `cli/` (`runyard`, for `runyard update` from 0.7). The `runyard` command itself is still built and installed with `runyard`.

### State at this version

- Runners declared in one file (`runyard sync`), named after their repository (`runyard-runner@owner.repo.n`), each in its repository's slice under `runyard.slice`.
- Seats: at most `max-concurrent-jobs` runners online per host; with a read token, seats go to repositories with queued jobs.
- Discovery of the repositories of an owner that want these runners (`serve`), organization runners in a selected-only runner group, refusal of public repositories and fork pull requests.
- Updates, OS maintenance and removals that never cut a running job, and leave every enabled runner running however they end.
- Tests against stand-ins of the system programs (`cargo test`) and against the real systemd 259 in a container (`cargo xtask systemd-test`).

[Unreleased]: https://github.com/yamanori99/runyard/compare/v0.16.0...HEAD
[0.16.0]: https://github.com/yamanori99/runyard/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/yamanori99/runyard/compare/v0.14.1...v0.15.0
[0.14.1]: https://github.com/yamanori99/runyard/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/yamanori99/runyard/releases/tag/v0.14.0
