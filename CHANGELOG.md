# Changelog

All notable changes to runyard are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project follows [Semantic Versioning](https://semver.org/) (in 0.x, an incompatible change of the commands, settings or host layout raises the minor version).

## [Unreleased]

### Added

- Dependabot proposes updates of the Rust dependencies and of the GitHub Actions once a month, one grouped pull request each (`.github/dependabot.yml`).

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

- `runyard update --host` moves a host's checkout of another origin aside (`/opt/lab-runner/src.before-<time>`) and clones the new one, so a host can follow runyard to a new repository.
- `cargo xtask check-public` also reads the denylist from `~/.config/runyard/denylist.txt`.

### Removed

- The compatibility package `cli/` (`lab-runner`, for `lab-runner update` from 0.7). The `lab-runner` command itself is still built and installed with `runyard`.

### State at this version

- Runners declared in one file (`runyard sync`), named after their repository (`runyard-runner@owner.repo.n`), each in its repository's slice under `runyard.slice`.
- Seats: at most `max-concurrent-jobs` runners online per host; with a read token, seats go to repositories with queued jobs.
- Discovery of the repositories of an owner that want these runners (`serve`), organization runners in a selected-only runner group, refusal of public repositories and fork pull requests.
- Updates, OS maintenance and removals that never cut a running job, and leave every enabled runner running however they end.
- Tests against stand-ins of the system programs (`cargo test`) and against the real systemd 259 in a container (`cargo xtask systemd-test`).

[Unreleased]: https://github.com/yamanori99/runyard/compare/v0.14.1...HEAD
[0.14.1]: https://github.com/yamanori99/runyard/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/yamanori99/runyard/releases/tag/v0.14.0
