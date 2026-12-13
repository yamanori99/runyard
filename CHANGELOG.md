# Changelog

All notable changes to runyard, as a user sees them. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a breaking change raises the minor version). The details are in the pull requests named under each release.

To upgrade to any release: `runyard update`, then `runyard sync`. Extra steps are listed under the release.

## [Unreleased]

### Changed

- Building runyard takes Rust 1.100 (was declared 1.88, never checked). The version is pinned in `rust-toolchain.toml` and follows the newest stable.
- The host commands `runyard host balance` and `runyard host recover`, old names of `host master` and `host wreck`, are removed.
- Breaking: an update takes over hosts of 0.20.0 and later. A host on an older version must be installed again (its runners removed, the old installation deleted); `runyard sync` stops before it changes anything there and says so. Support for releases before 0.19 (`runyard-balance`, `runyard-recover`) and for an installation under the old name lab-runner is gone. So is support for runners of older layouts: names before 0.10 (`gha-` users, `actions.runner.*` units), runners that run `runsvc.sh` (registered before 0.18; a sync registers such a runner again), and the paused-runner list of 0.7; `host prepare-runner` and `host forget-service` are removed.

### Fixed

- A development build of the commit that makes a release (version 0.21.0, before its tag) was refused by `update --dev` and by hosts on the `dev` channel, because its version is not a pre-release. It is now taken; the commit and "dev build" are still checked.
- When systemd re-executed itself in the middle of an update (a package upgrade or needrestart does that during apt), the view of the update ended and `sync` reported that the update had stopped without a result, while it went on. The view now waits for systemd to answer, and takes a unit as ended only once it has read so for 10 s (systemd can call a running unit inactive while it re-executes).
- A runner started again after its job kept its seat without the memory check, so a runner that ran a light job could come back for a heavy one: four heavy jobs ran on a budget for two. It now keeps its seat only if there is room for the job it may take next; if not, it waits and goes online first when room is made.
- `status` without sudo says it cannot read the read tokens instead of saying there are none.
- A job whose event did not say whether its repository is public ran, relying on the check at registration; it is now refused.
- A repository made public after its runners were registered kept them online until its next job was refused. runyard-master now asks GitHub every 5 minutes whether each served repository is public; the runners of one that is get no seat (an idle one goes on standby), and `status` and `doctor` say so in red until `runyard sync` removes them.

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
