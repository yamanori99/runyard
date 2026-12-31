# Changelog

All notable changes to runyard, as a user sees them. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a breaking change raises the minor version). The details are in the pull requests named under each release.

To upgrade to any release: `runyard update`, then `runyard sync`. Extra steps are listed under the release.

## [Unreleased]

### Added

- `runyard status --all` shows every host of your declaration, one line each: ok, a pending reboot, a problem, out of reach, or not known. It asks all hosts at the same time and needs no sudo password. A host that does not answer within `status-timeout` seconds (a new key at the top of the declaration, 20 by default) is said to be out of reach. A host shows as not known until it runs this version. `status --json` has a new field, `reboot_pending`.

### Changed

- **Breaking:** `job-network` is `isolated` by default, and no longer experimental. Each runner has a network of its own, out to the internet through NAT only. A job's `localhost` is its own, so a job can no longer reach a service that runs on the host. This applies to every host whose declaration does not name `job-network`, from its update on. A host whose network uses the `/24` of `10.237.0.1`, or whose firewall drops forwarded traffic, brings no runner online, and `runyard doctor` says why. To keep the behavior of before, write `job-network = "shared"` in the host's `config` before the update.
- A job no longer sees what runyard keeps about the host: the seats (`/run/runyard-seats`), what runyard-scout found on GitHub, and the records of past jobs (`/var/lib/runyard`). That state names the jobs of every repository the host serves, and a runner's unit now keeps it out of sight. What the job hooks need to know about their own runner (its seat, a stop for lack of memory, the stuck jobs of its repository) root writes to `/run/runyard-job`, readable by that runner's group only. runyard-scout's files are now in `/run/runyard-scout/out`. `status` and `doctor` read as before.
- `runyard sync` asks for the sudo passwords of all hosts in a row, right after you confirm the plan. Before, each host asked for its own when its turn came, some of them minutes later. Each password is tried at once and sent to its own host only, and a wrong one is asked for again before the next host. An Enter typed before a question is no answer to it, an empty answer is asked for once more, and Enter alone then leaves that host out. The passwords are kept in memory while `sync` runs and are not stored. The hosts are then made ready and changed at the same time, without waiting for you.
- The hosts of a declaration divide GitHub's request limit by their number, where each planned with a quarter of it before, and look for queued jobs one after the other instead of at the same moment. A host asks less often while all its seats have a job. `sync` writes the new setting `github-share` to each host that runs this version, so run it once more after the hosts are updated, and for all hosts whenever you add or remove one.
- `runyard sync` reads the state of all hosts at the same time, not one after another, and says at the end how long its stages took.
- `runyard sync` makes one SSH connection to each host and uses it for all its steps, where each step made its own before. `~/.ssh/config` is read once per host, for that connection, so a `Match exec` there no longer runs for every step. Over a slow way to a host (a relay, a jump host) the hosts are ready sooner.
- `runyard sync` says what it does on each host while it makes them ready: the tokens, the build it copies and its size, and when the host is ready.
- Commands over SSH wait up to 30 seconds for a connection, not 10. `runyard status --all` keeps its own limit (`status-timeout`).
- Building runyard takes Rust 1.101 (`rust-toolchain.toml`). The prebuilt releases are not affected.

### Fixed

- `runyard status` ends with exit code 0 while a runner is between two jobs. It ended with 1, as if something were wrong.

## [0.23.1] - 2026-12-29

### Fixed

- Seats: one repository that GitHub does not tell of (deleted, renamed, or out of the read token's reach) no longer puts every repository's seats by turns, only its own.
- When GitHub refuses requests because too many came in a short time, runyard waits as long as GitHub asks, no longer up to an hour.
- OS maintenance no longer records a reboot as failed when the runners are on standby after it.
- The clock check against GitHub takes the median of three answers, so one old answer no longer refuses a right clock.
- `sync` with changes on more than one host shows each host's progress under that host's name.

### Known issues

- Jobs GitHub cancels as "not acquired": re-run them.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.23.0...v0.23.1

## [0.23.0] - 2026-12-20

### Action required

- `os-update-*` settings are now `maintenance-*`: rename them in your declaration.
- `max-concurrent-jobs` and `min-free-gib` default to `auto`: declare a number to keep yours.

### Highlights

- `sync` registers again runners whose registration GitHub lost.
- `doctor` names everything runyard leaves on a host that its records do not explain.
- Fixed: renaming a repository no longer deletes its runners on GitHub; hosts stay within the read token's rate limit.

### Known issues

- Jobs GitHub cancels as "not acquired": re-run them.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.22.0...v0.23.0

## [0.22.1] - 2026-12-16

### Fixed

- `doctor` no longer warns that the file system grew, when it grew by a little: logs and caches grow until their own clean-up (the runners' `_diag` after 14 days, the journal after 30), so it reports a growth that goes on at every hourly look with no job running only when it is 1 GiB or more over those hours. The bytes it counts are now those in use, as `df` shows them, without the blocks that ext4 keeps for root (about 5 % of the disk), which it had counted as used.
- `status` and `doctor` no longer show a runner that has just ended its job as "activating (auto-restart)" or as a failure: a runner takes one job per start and the unit starts it again within seconds, which they now call "between jobs". When a runner does fail, `status` names it by its number ("#3: failed (failed)") instead of by its long unit name, which stretched the table.
- The installation reads apt's package lists again and tries once more (up to three runs) when `apt-get install` fails, for example when the archive has replaced a package since the lists were read and answers 404 for the old version.
- Removing the last runner of a repository (or an update that drops its slice) stops the repository's slice; it stayed loaded, empty, until the next boot.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.22.0...v0.22.1

## [0.22.0] - 2026-12-15

This release closes a number of security findings, changes the shape of the declaration file, and makes `sync` stop instead of guessing. Read Upgrade first.

### Upgrade

- Hosts older than 0.21.0 are no longer taken over: `sync` stops before it changes them, and they are installed again with `runyard init --host`.
- The declaration file is `runyard.toml` (was `fleet.toml`, still read until 0.23, with a note) and `$RUNYARD_FILE` (was `$RUNYARD_FLEET`). `sync --follow` is `sync --watch`; `sync --apply` is gone (`sync` asks after the plan, and `--yes` does not ask).
- `[[repo]]` tables are gone. Name each host's repositories in `serve` (`[defaults] serve = ["owner/repo", ...]`, or a host's own `serve`), and set a repository's `labels` and `runs-on` in `[repos."owner/repo"]`. A file with `[[repo]]` stops `sync`, which prints the lines to write in its place.
- Scripts that read `status --json`: the list is `runners` (was `instances`), a runner's name is `name` (was `instance`), the seats are `seats` (was `job_slots`); the output carries `"schema": 1`. `doctor --json` is new.
- A host that is not kept up to date takes no job: see `stale-after-hours` below. A host on a runyard older than the minor before the latest release (for 0.22.0: 0.20 and older) takes none either; `doctor` says so and points to `runyard sync`.
- On a host updated from 0.21, `doctor` may name `/var/lib/runyard/token-expiry` as placed by no release: it is left from before and nothing reads it. Remove it with `sudo rm -r /var/lib/runyard/token-expiry`.
- Each host now runs three more processes, runyard-scout, runyard-observe and, as a timer, runyard-probe. `doctor` fails when one is not running, and an update that leaves one down is taken back.

### Security

- A host installs a new build as root without running anything from the checkout in `/opt/runyard/src`. A release is installed only if its build provenance names `release.yml` of runyard's repository, the release's tag, and a runner GitHub hosts; a development build, `dev.yml` on `main`. `install.sh` verifies the provenance by default and needs `gh` for it.
- The release workflow publishes only a tag whose commit is on `main` or a `release-X.Y` branch. Workflows pin each action to a commit, and the token that opens release pull requests is never in a job that runs cargo.
- runyard-scout, which holds the read tokens, runs as a user systemd makes for it, not as root.
- Before each start of a runner, root puts it back to a clean state (its home keeps only the runner and an empty work area; processes of its user outside the runner's unit are killed). A runner that cannot be cleaned does not start.
- Jobs no longer see the system bus or Avahi's socket.
- `deny-networks` (`CIDR:reason,...`) keeps jobs off more ranges than the private ones, such as a site's own network past its router. `doctor` names the first public address jobs reach past the router, and `sync` looks up who holds it (RDAP through rdap.org, from your machine, kept 30 days) and suggests the line to declare. `sync --no-rdap` or `RUNYARD_NO_RDAP=1` sends nothing.
- A host remembers every repository it has served. `doctor` and `sync` warn when one has become public, its idle runners are stopped at once and their home and work area emptied, and `sync` removes them. `sync` suggests a `runyard CI | Do not publish` badge for each README without one; until it is there, the repository's jobs show a warning.
- `runyard --version` and the first lines of `sync` say where the program comes from: a release, a development build, or built locally. `sync` with a locally built runyard shows its plan and changes no host unless `--allow-local-build` is given.
- CI checks the dependencies for known vulnerabilities, yanked versions, licenses and sources (`cargo deny`).

### Added

- `job-network = isolated` (experimental, off by default): each runner gets a network of its own, out to the internet through NAT only. A job's `localhost` is its own, and a connection to a denied address fails at once and is named in the job's log.
- `stale-after-hours` (default 48): a host takes no job unless its channel made sure within that time that it runs a current runyard; otherwise `doctor` fails and `runyard sync` brings it up to date. With `channel = "off"` this is not checked.
- `doctor` names running services a runner host does not need (ModemManager, multipathd, udisks2, upower, and snapd when no snap is installed) with the command that turns them off. runyard does not stop them; a service listed in `expected-services` is not named.
- Each release carries a manifest of what it places on a host. An update removes what the release before placed and the new one does not, and a rollback puts back the units of the release it returns to. Settings and tokens in `/etc/runyard` are never removed.
- `sync` does all of it: it brings the configuration repository forward when it is only behind origin, plans a newer runyard for this machine first, and waits up to 15 minutes for the default branch's development build rather than installing an older one. Ctrl-C, the limit, or an unanswered GitHub stop it with nothing changed.
- `sync --verbose` and `update --verbose` show each setting with its default and where it is declared, each repository, and each check of a build.
- When a queued job keeps waiting while a runner of its repository is idle, `status` and `doctor` name it and ask for a re-run, and the job's log says so.
- Release notes begin with the commands that install the release.

### Changed

- `sync`, `update`, `doctor`, `status`, `init`, `add` and `remove` say what they do in fewer lines: a heading, one line per step that says how it ended, a step's own output only when it failed (or with `--verbose`), and a last line with the result and what to type next. A host of this version sends its output as events for your machine to lay out; a host of before is shown as before. `--help` names the exit codes (0 done, 1 found wrong, 2 could not run, 3 not now).
- A release is named X.Y.Z everywhere (`update --release 0.21.1`; `v0.21.1` is still taken). `version = "dev@<commit>"` takes the commit's first 12 digits or more.
- runyard-master seats only on fresh input: runyard-scout's answers (demand 90 s, network 15 minutes) and runyard-observe's look (10 s). scout asks about up to 4 repositories at once; a repository GitHub does not answer for keeps its last answer while that is fresh.
- Installing or updating a host fetches GitHub CLI's apt key each time, so that a new key replaces the old one; a key that cannot be fetched keeps the one in place.
- `runyard add` is what `sync` runs on a host; add a repository to `serve` and run `runyard sync` (`add --reregister` stays).
- Branches: each minor release X.Y.0 starts `release-X.Y` for its patch releases; fixes labeled `backport` on `main` are cherry-picked onto it, and the older `release-*` branch is deleted.

### Fixed

- `sync` said a host was as declared when the update had not switched the build in (a job ran past the wait, a step failed, the update was stopped); it now compares versions and ends with `still <version>: <build> was not switched in` and exit code 1.
- The newest development build was taken to be the first that GitHub lists, which is not always the newest; `update --dev`, `sync` and hosts on `channel = "dev"` could take an older build. A run for a commit the default branch has moved past is skipped as a whole (shown grey) and never taken for the newer commit's build.
- `sync` stops with nothing changed when it cannot tell whether a newer runyard is published, instead of going on as if there were none. It also says when it cannot read a README for the badge, and when a host uses the unit file built into the program.
- A runner could lose a job it had just taken when runyard-master moved its seat to another repository: the job ran no step, and GitHub ended it about 10 minutes later. A runner that acknowledged a job in the last minute now counts as busy, and an idle runner is not taken offline for 2 minutes after a job of its repository is queued.
- `doctor` named `/var/lib/runyard/.run-update.lock`, the lock that runyard's own update takes, as a file placed by no release.
- `sync` showed the end of a line of a host's update output, or nothing of it; after a password typed for sudo it went on one line down and to the right.

### Known issues

- GitHub sometimes keeps a queued job for a runner that never receives it, and cancels the job after a while as "not acquired by Runner of type self-hosted even after multiple attempts". It has been seen when many jobs of one repository are queued at once; a likely cause is that a runner, which runs one job per start, is offered a second job just as it took one, and leaves it. Re-run the job: it goes to a runner that is online. `status` and `doctor` name such a job after it has waited 10 minutes, and, from 0.23, for a day after GitHub cancelled it.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.21.0...v0.22.0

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

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.20.0...v0.21.0

## [0.20.0] - 2026-12-13

### Added

- `status` lists the running jobs with their GitHub address, the job's page once GitHub confirms which job it is (else the run's, said so); `--json` adds a `job` field. runyard-master's journal and the note a stopped job gets name the job and its address too, and M3 says when it slows a job.

### Fixed

- While an update or OS maintenance drained the runners, runyard-master stopped sharing memory between the jobs still running: a job slowed beside others stayed slowed after they ended. Now only the seats wait for the drain.
- The drain looks every 2 s instead of 15 s, so a runner whose job ended is less likely to take the next one first.
- Tidier output: runners started again after `--cancel` are listed by repository, `status` says "on standby" and wraps its table to the terminal, the clock line is shorter.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.19.2...v0.20.0

## [0.19.2] - 2026-12-13

### Fixed

- A runyard-master that hangs is restarted by systemd (watchdog), not only one that ends. The network check and the look at GitHub's queue are bounded in time.
- `update` output: the drain names the runners (`owner/repo #n`), their jobs and when they started, and says what you can do while it waits. On a terminal, a step's "..." line is replaced when the step ends, and long lines wrap.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.19.1...v0.19.2

## [0.19.1] - 2026-12-13

### Fixed

- Nightly OS maintenance never ran: it took a resident unattended-upgrades helper for an installation in progress.
- A job's memory is counted without the file cache (its working set), so it no longer looks several GiB bigger than it is.
- A runner on standby for 7 days still gets a seat while free seats are held back, so that GitHub does not remove it.
- `doctor` and `--help` wrap to the terminal; "job slot" is "seat" everywhere; runyard-master no longer repeats why a seat stays empty.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.19.0...v0.19.1

## [0.19.0] - 2026-12-12

### Changed

- Seats alone keep the limit on jobs at once. `slot-wait-seconds` and `pause-when-full` are retired (the update removes them).
- Processes and units are named by role: `runyard-master` (seats, network, memory), `runyard-wreck` (recovery) and `runyard-clerk` (job hooks).
- `sync` fetches the configuration repository first and stops, changing nothing, if the checkout is behind, has uncommitted changes or is on another branch.
- Memory: runyard learns how much each job uses and keeps that room for it; M4, which stops a job, is a last resort. What a finished job leaves running is ended.
- `doctor` warns while the host is on Wi-Fi. The job log starts with runyard's version and the host.

### Upgrading

- Remove `slot-wait-seconds` and `pause-when-full` from your declaration if you set them.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.18.3...v0.19.0

## [0.18.3] - 2026-12-12

### Fixed

- runyard-master stopped a job that ran alone, after `max-concurrent-jobs` was raised. Now a job is stopped only while another job within its share waits for memory.
- A stopped job ends its steps with exit code 137, runs its `if: always()` steps, and its log says why.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.18.2...v0.18.3

## [0.18.2] - 2026-12-12

### Fixed

- Jobs could not unpack tar archives with nested directories (`actions/checkout` failed with "Cannot mkdir: Function not implemented").
- After an update, runners stayed offline for 10 minutes after a failed network check of the previous release.
- `doctor` asks GitHub less often and names its rate limit when it is used up.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.18.1...v0.18.2

## [0.18.1] - 2026-12-12

### Fixed

- The network check took the LAN as reachable on a real host, so no runner went online. It now checks with UDP.
- `doctor` no longer reports the check's own units or netplan's Wi-Fi service as unknown.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.18.0...v0.18.1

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

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.17.1...v0.18.0

## [0.17.1] - 2026-12-12

### Fixed

- `update` and `install.sh` could not find the latest release right after the first one.

**Full Changelog**: https://github.com/yamanori99/runyard/compare/v0.17.0...v0.17.1

## [0.17.0] - 2026-12-12

The first release. runyard is experimental.

- Runs self-hosted GitHub Actions runners for private repositories on your Ubuntu 26.04 hosts, driven over SSH from your workstation. Admin rights stay in `gh` on your workstation.
- `sync` makes the hosts match a declaration kept in your own private repository: runners, `CI_RUNS_ON` and organization runner groups.
- Runners have their own users, are cleaned up after every job, and refuse public repositories and pull requests from forks.
- A host runs a set number of jobs at once; seats go to repositories with queued jobs, or by turns.
- Updates never cut a job. Releases are verified (SHA-256 and build provenance) before they are installed.

**Full Changelog**: https://github.com/yamanori99/runyard/commits/v0.17.0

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
