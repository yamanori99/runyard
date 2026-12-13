# Changelog

All notable changes to runyard, as a user sees them. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a breaking change raises the minor version). The details are in the pull requests named under each release.

To upgrade to any release: `runyard update`, then `runyard sync`. Extra steps are listed under the release.

## [Unreleased]

## [0.21.1] - 2026-12-13

### Fixed

- Harden the runner directory's permissions: it is read-only to a runner's jobs, and a runner whose `.env` differs from what registration wrote is not started (doctor says why).

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.21.0...v0.21.1

## [0.21.0] - 2026-12-13

### Upgrade

- Hosts on 0.20.0 or later are taken over by `runyard sync`; an older host must be installed again (`sync` stops before it changes anything there and says so).
- The default runner label is now `runyard` (was `lab`). To keep `lab`, declare `labels = "lab"` under `[defaults.config]` before you sync; otherwise `sync` registers the runners again with `runyard` once they are idle, and `CI_RUNS_ON` follows. Workflows that use `runs-on: ${{ vars.CI_RUNS_ON }}` need no change.
- Hosts are updated with `runyard sync` only. Set `channel` (`release` or `dev`) or `version` per host in your declaration; `runyard update --host`, `update --all` and `sync --now` are gone. `runyard update` updates your workstation only.
- The setting `follow` is now `channel`, and `runyard-runner-follow.timer` is `runyard-runner-update.timer`; an update renames both on the host. `add --allow-public` is gone: public repositories are always refused.
- Removed settings (`count`, `instance`, `slot-wait-seconds`, `pause-when-full`) stop `sync`, named by their line: delete them from your declaration.
- Building from source takes Rust 1.100 (`rust-toolchain.toml`). The prebuilt releases are not affected.

### Changed

- Breaking: hosts on releases before 0.20.0 are no longer taken over, and support for older layouts is gone: releases before 0.19 (`runyard-balance`, `runyard-recover`), the old name lab-runner, runners named before 0.10 (`gha-` users, `actions.runner.*` units), runners that run `runsvc.sh` (registered before 0.18; a sync registers such a runner again), the paused-runner list of 0.7, and `host prepare-runner`, `host forget-service`, `host balance` and `host recover`.
- Breaking: one way to change a host. `runyard sync` shows its plan, asks, and brings each host to the declaration, runyard's own version included; its last line says per host what runs now and what to do next. A host with a `channel` also updates itself in its maintenance window: it checks the build (SHA-256, provenance), waits for running jobs until the window ends, checks itself after the switch, goes back if the new version does not work, and never installs that version again.
- Breaking: the default runner label is `runyard`, and `CI_RUNS_ON` is made from the hosts' labels (hosts with different labels stop `sync`).
- Breaking: every repository gets as many runners as the host has seats (`max-concurrent-jobs`); the per-repository `count` is retired.
- Each runner start runs one job (`run --once`): a drain no longer lets a runner take a new job, and a runner comes back for its next job only if there is memory for it.
- Every setting that differs from the defaults is shown, with where it comes from, in `sync`, `status` and `doctor`; a setting set by hand and not declared goes back to its default.
- An update first asks the new version whether it can take the host over; if a setting must be changed by you, it stops before changing anything and says which line and why.
- Development builds: `runyard update --dev` installs the newest build of `main`, checked like a release, numbered as `0.21.0-DEV.54`.
- Building runyard takes Rust 1.100, pinned in `rust-toolchain.toml` and following the newest stable.

### Added

- Seats go first to the repositories whose queued jobs fit: an idle runner counts as the heaviest queued job it may take, and a job without a record counts as the nearest one with a record.
- No new seat while two or more jobs keep waiting for CPU; `status` and `doctor` say why free seats are held back (memory, disk, CPU, network).
- runyard.slice is limited so that the host keeps memory for itself whatever the jobs do.
- A 10-second record of each job's memory, swap, pressure and CPU (the newest 10 runs per job) under `/var/lib/runyard/series/`.
- The job's log starts with where it runs: host, OS, runyard's version.
- A job that waits 10 minutes is named with its URL in runyard-master's journal.
- A repository made public after its runners were registered gets no seat (checked every 5 minutes); `status` and `doctor` say so until `runyard sync` removes its runners.
- Workflow templates for Julia, Python, Rust and Lean.

### Fixed

- A job no longer waits for a runner that runyard stopped the moment GitHub handed the job to it.
- A runner started again after its job kept its seat without the memory check, so four heavy jobs could run on a budget for two.
- An update view that ended when systemd re-executed itself during apt (the update went on; `sync` said it had stopped).
- A job whose event does not say whether its repository is public is refused.
- `sync` installed a build on a host by running a DNS tool named `host`; an update to a newer development build was reported as going back; `status` without sudo said there were no read tokens.
- `runyard sync` asks for the sudo password once per host, also when it moves a host to 0.21.
- A development build of a release commit (before its tag) was refused by `update --dev` and by hosts on the `dev` channel.

Pull requests: [#46](https://github.com/yamanori99/runyard/pull/46) to [#110](https://github.com/yamanori99/runyard/pull/110).

## [0.20.0] - 2026-12-13

### Added

- `status` lists the running jobs with their GitHub address, the job's page once GitHub confirms which job it is (else the run's, said so); `--json` adds a `job` field. runyard-master's journal and the note a stopped job gets name the job and its address too, and M3 says when it slows a job.

### Fixed

- While an update or OS maintenance drained the runners, runyard-master stopped sharing memory between the jobs still running: a job slowed beside others stayed slowed after they ended. Now only the seats wait for the drain.
- The drain looks every 2 s instead of 15 s, so a runner whose job ended is less likely to take the next one first.
- Tidier output: runners started again after `--cancel` are listed by repository, `status` says "on standby" and wraps its table to the terminal, the clock line is shorter.

Pull requests: [#41](https://github.com/yamanori99/runyard/pull/41), [#44](https://github.com/yamanori99/runyard/pull/44).

## [0.19.2] - 2026-12-13

### Fixed

- A runyard-master that hangs is restarted by systemd (watchdog), not only one that ends. The network check and the look at GitHub's queue are bounded in time.
- `update` output: the drain names the runners (`owner/repo #n`), their jobs and when they started, and says what you can do while it waits. On a terminal, a step's "..." line is replaced when the step ends, and long lines wrap.

Pull requests: [#40](https://github.com/yamanori99/runyard/pull/40).

## [0.19.1] - 2026-12-13

### Fixed

- Nightly OS maintenance never ran: it took a resident unattended-upgrades helper for an installation in progress.
- A job's memory is counted without the file cache (its working set), so it no longer looks several GiB bigger than it is.
- A runner on standby for 7 days still gets a seat while free seats are held back, so that GitHub does not remove it.
- `doctor` and `--help` wrap to the terminal; "job slot" is "seat" everywhere; runyard-master no longer repeats why a seat stays empty.

Pull requests: [#39](https://github.com/yamanori99/runyard/pull/39).

## [0.19.0] - 2026-12-12

### Changed

- Seats alone keep the limit on jobs at once. `slot-wait-seconds` and `pause-when-full` are retired (the update removes them).
- Processes and units are named by role: `runyard-master` (seats, network, memory), `runyard-wreck` (recovery) and `runyard-clerk` (job hooks).
- `sync` fetches the configuration repository first and stops, changing nothing, if the checkout is behind, has uncommitted changes or is on another branch.
- Memory: runyard learns how much each job uses and keeps that room for it; M4, which stops a job, is a last resort. What a finished job leaves running is ended.
- `doctor` warns while the host is on Wi-Fi. The job log starts with runyard's version and the host.

### Upgrading

- Remove `slot-wait-seconds` and `pause-when-full` from your declaration if you set them.

Pull requests: [#35](https://github.com/yamanori99/runyard/pull/35), [#36](https://github.com/yamanori99/runyard/pull/36), [#37](https://github.com/yamanori99/runyard/pull/37).

## [0.18.3] - 2026-12-12

### Fixed

- runyard-master stopped a job that ran alone, after `max-concurrent-jobs` was raised. Now a job is stopped only while another job within its share waits for memory.
- A stopped job ends its steps with exit code 137, runs its `if: always()` steps, and its log says why.

Pull requests: [#34](https://github.com/yamanori99/runyard/pull/34).

## [0.18.2] - 2026-12-12

### Fixed

- Jobs could not unpack tar archives with nested directories (`actions/checkout` failed with "Cannot mkdir: Function not implemented").
- After an update, runners stayed offline for 10 minutes after a failed network check of the previous release.
- `doctor` asks GitHub less often and names its rate limit when it is used up.

Pull requests: [#32](https://github.com/yamanori99/runyard/pull/32), [#33](https://github.com/yamanori99/runyard/pull/33).

## [0.18.1] - 2026-12-12

### Fixed

- The network check took the LAN as reachable on a real host, so no runner went online. It now checks with UDP.
- `doctor` no longer reports the check's own units or netplan's Wi-Fi service as unknown.

Pull requests: [#29](https://github.com/yamanori99/runyard/pull/29), [#30](https://github.com/yamanori99/runyard/pull/30).

## [0.18.0] - 2026-12-12

### Added

- Jobs reach the internet, not the LAN; exceptions are declared with a reason (`allow-networks`). Runners go online only after the host has checked this.
- runyard keeps the runners' actions/runner version and follows new versions hourly, checked and with a way back.
- Memory is shared like CPU: each job keeps a share and may use what the others leave.
- A job runs apart from its runner process, so ending or killing a job leaves the runner online (`runyard host stop-job`).
- Default thread counts for jobs' tools; a runner on standby for 7 days gets a seat so that GitHub keeps it; warnings before a read token expires.
- `doctor` reports whatever it does not expect on a host, and what keeps growing.

### Changed

- Runners without a seat are on standby with their unit stopped, and one process starts them. Runner units are hardened.

### Upgrading

- After `update --host`, run `runyard sync --apply` once: it registers each runner again so that runyard keeps its version.

Pull requests: [#18](https://github.com/yamanori99/runyard/pull/18), [#19](https://github.com/yamanori99/runyard/pull/19), [#20](https://github.com/yamanori99/runyard/pull/20), [#21](https://github.com/yamanori99/runyard/pull/21), [#22](https://github.com/yamanori99/runyard/pull/22), [#23](https://github.com/yamanori99/runyard/pull/23), [#24](https://github.com/yamanori99/runyard/pull/24), [#25](https://github.com/yamanori99/runyard/pull/25), [#26](https://github.com/yamanori99/runyard/pull/26), [#27](https://github.com/yamanori99/runyard/pull/27), [#28](https://github.com/yamanori99/runyard/pull/28).

## [0.17.1] - 2026-12-12

### Fixed

- `update` and `install.sh` could not find the latest release right after the first one.

Pull requests: [#17](https://github.com/yamanori99/runyard/pull/17).

## [0.17.0] - 2026-12-12

The first release. runyard is experimental.

- Runs self-hosted GitHub Actions runners for private repositories on your Ubuntu 26.04 hosts, driven over SSH from your workstation. Admin rights stay in `gh` on your workstation.
- `sync` makes the hosts match a declaration kept in your own private repository: runners, `CI_RUNS_ON` and organization runner groups.
- Runners have their own users, are cleaned up after every job, and refuse public repositories and pull requests from forks.
- A host runs a set number of jobs at once; seats go to repositories with queued jobs, or by turns.
- Updates never cut a job. Releases are verified (SHA-256 and build provenance) before they are installed.

Pull requests: [#15](https://github.com/yamanori99/runyard/pull/15), [#16](https://github.com/yamanori99/runyard/pull/16).

[0.20.0]: https://github.com/yamanori99/runyard/releases/tag/v0.20.0
[0.19.2]: https://github.com/yamanori99/runyard/releases/tag/v0.19.2
[0.19.1]: https://github.com/yamanori99/runyard/releases/tag/v0.19.1
[0.19.0]: https://github.com/yamanori99/runyard/releases/tag/v0.19.0
[0.18.3]: https://github.com/yamanori99/runyard/releases/tag/v0.18.3
[0.18.2]: https://github.com/yamanori99/runyard/releases/tag/v0.18.2
[0.18.1]: https://github.com/yamanori99/runyard/releases/tag/v0.18.1
[0.18.0]: https://github.com/yamanori99/runyard/releases/tag/v0.18.0
[0.17.1]: https://github.com/yamanori99/runyard/releases/tag/v0.17.1
[0.17.0]: https://github.com/yamanori99/runyard/releases/tag/v0.17.0
