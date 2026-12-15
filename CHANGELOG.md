# Changelog

All notable changes to runyard, as a user sees them. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a breaking change raises the minor version). The details are in the pull requests named under each release.

To upgrade to any release: `runyard update`, then `runyard sync`. Extra steps are listed under the release.

## [Unreleased]

### Upgrade

- Your declaration: replace each `[[repo]]` table by the repository in `serve` (`[defaults] serve = ["owner/repo", ...]`, or a host's own `serve`); `labels` and `runs-on` of a repository go in `[repos."owner/repo"]`. `sync` stops on `[[repo]]` and writes out the lines to put in its place.
- The declaration file is `runyard.toml` (was `fleet.toml`, read until 0.23) and `$RUNYARD_FILE` (was `$RUNYARD_FLEET`). `sync --follow` is `sync --watch`; `sync --apply` is gone.
- Scripts that read `status --json`: the list is `runners` (was `instances`), a runner's name `name` (was `instance`), the seats `seats` (was `job_slots`).
- Hosts get two new resident processes, runyard-scout and runyard-observe; `doctor` fails when one is not running, and an update that leaves one down is taken back.

### Changed

- `sync --no-rdap` (or `RUNYARD_NO_RDAP=1`) does not ask rdap.org who holds the address past a host's router; no line to declare is suggested then.
- `runyard --version` and the first lines of `sync` say where the program comes from: a release, a development build, or built locally. `sync` with a locally built runyard shows its plan and changes no host, unless `--allow-local-build` is given.
- A host whose runyard is older than the minor before the latest release (for 0.22.0: 0.20.x or older) takes no job; `doctor` fails and points to `runyard sync`. Its channel keeps the latest release's tag when it looks. With `channel = "off"` this is not checked.
- `doctor` names services a runner host does not need that run (ModemManager, multipathd, udisks2, upower, and snapd when no snap is installed), with the command that turns them off. runyard does not stop them; one declared in `expected-services` is not named.
- A host takes no job unless its channel made sure within `stale-after-hours` (default 48; at least the days between its OS maintenance windows and one more) that it runs a current runyard, and the newest look did not find that it cannot take the newest release by itself. Otherwise `doctor` fails and `runyard sync` brings it up to date. With `channel = "off"` this is not checked.
- Installing or updating a host fetches GitHub CLI's apt key every time, so that a new key replaces the old one; a key that cannot be fetched keeps the one in place.
- When a served repository becomes public, its idle runners are stopped at once (also on a host without a limit on concurrent jobs) and their home and work area are emptied; `status` and `doctor` say so. `runyard sync` removes the runners.
- Before each start of a runner, root puts it back to a clean state: its home keeps only the runner and an emptied work area, the shell init files come again from /etc/skel, and processes of its user outside the runner's unit are killed. The job-completed hook still cleans up after each job; a runner that cannot be cleaned does not start, and its journal says why.
- runyard-scout runs as a user systemd makes for it (`DynamicUser=`), not root: it gets the read tokens as credentials, writes only `/run/runyard-scout` (where its answers and the tokens' expiry now are) and has no capabilities. The network check moved to a process of its own, runyard-probe (a timer, as root). `runyard token set` and `token remove` restart runyard-scout so that it sees the change.
- CI checks the dependencies for known vulnerabilities, yanked versions, licenses and sources (`cargo deny`, `deny.toml`), on each change of them and weekly.
- Jobs no longer see the system bus or Avahi's socket; they need neither.
- `deny-networks` (CIDR:reason,...) keeps jobs off ranges besides the private ones, such as a site's network past its router. A host looks past its router every 6 hours; `doctor` names what jobs reach there, and `sync` looks up who holds it (RDAP, from your machine, kept 30 days) and suggests the line to declare.
- A host installs a new build by itself as root: the build is checked in a directory of root's own, a delivered build is copied out of the admin user's home first and its provenance is verified again where the host has a read token, and nothing from the checkout in /opt/runyard/src is run (before: `host/install-cli.sh` of that checkout).
- A release is installed only if its build provenance says it was built by `release.yml` of runyard's repository, from the release's tag, on a runner GitHub hosts (before: by any workflow of the repository); a development build, by `dev.yml` from `main` at its commit, as before, and now also on a runner GitHub hosts. `install.sh` verifies the provenance by default and needs `gh` for it (`RUNYARD_VERIFY_PROVENANCE=0` skips it, not recommended).
- The release workflow publishes only a tag whose commit is on `main` or on its `release-X.Y` branch. The workflows pin each action to a commit, and the token that pushes and opens the release pull requests is never in a job that runs cargo.
- Each release carries a manifest of what it places on a host. An update removes what the release before placed and the new one no longer does (a unit is turned off first), a rollback puts back the units of the release it returns to, and state the kept releases no longer use is removed when its last release is pruned; settings and tokens in /etc/runyard are never removed. `doctor` reports anything in runyard's places that no release placed (check "placed files") and leaves it alone. Hosts updated from a release before this one get their first manifest with the update; what is left from before is reported, not removed.
- `doctor` checks that runyard-master, runyard-observe and runyard-scout run and that runyard-observe's look is fresh (a failure each); after an update, the host waits for all of them before it checks it, and takes the update back when one does not come up (before: runyard-master only).

- Breaking: hosts on releases before 0.21.0 are no longer taken over: a version takes over hosts from the minor release before it (`cargo xtask release next-dev minor` raises it with each minor, and a test holds it there). `sync` and the update stop for an older host (before: `sync` from 0.8.0); it is installed again with `runyard init --host`. The plan steps kept for hosts before 0.18 and the units kept for a rollback to 0.20 are gone.
- A release is named X.Y.Z everywhere: `update --release 0.21.1` (`v0.21.1` is still taken), and a declaration's `version = "v0.21.1"` is taken with a note to write `"0.21.1"`. `version = "dev@<commit>"` takes the commit's first 12 digits or more, as `update --dev <commit>` does.
- Output has no `·` (nor `|` in place of it): a heading is the title in bold and its subject two spaces after it (`host-a  runyard doctor`), and a runner's folded checks are joined by commas.
- The help names the exit codes (0 done, 1 found wrong, 2 could not run, 3 not now), and says what `--host` means for `sync`.
- Breaking: the declaration is `runyard.toml` (was `fleet.toml`) and `$RUNYARD_FILE` (was `$RUNYARD_FLEET`); the old names are read until 0.23, with a note. `sync --follow` is `sync --watch`, and `sync --apply` is gone (`sync` asks after the plan; `--yes` does not ask).
- Breaking: `[[repo]]` tables are gone from the declaration: `serve` names the repositories of each host (`[defaults] serve` for the hosts without their own), and `[repos."owner/repo"]` sets `labels` and `runs-on`. A file with `[[repo]]` stops `sync` with the lines to write in its place.
- Breaking: `status --json` names its list `runners` (was `instances`), a runner's name `name` (was `instance`) and the seats `seats` (was `job_slots`), and carries `"schema": 1`. New: `doctor --json` (`schema`, `host`, `version`, `checks`, `counts`). `doctor --plain` is kept, hidden: runyard-update reads it after an update.
- A new resident process, runyard-scout, asks GitHub and checks the network; runyard-master no longer reads a token and uses scout's answers only while they are fresh (demand 90 s, network 15 minutes), else seats by turns and runners offline.
- A new resident process, runyard-observe, looks at the runners' jobs, memory, CPU and disk and keeps what each job used; runyard-master gives a seat only on a look at most 10 s old (else none, and status says why), and no longer reads the jobs itself to decide.
- runyard-scout asks GitHub about up to 4 repositories at once, and a repository GitHub does not answer for (not reached, or its own error) keeps its last answer while that is fresh (status says so); before, one slow repository held up the look and one failure put every seat back to turns.
- Release notes end with a link to the commits since the previous release.
- Releases: each minor release X.Y.0 starts the branch `release-X.Y` for its patch releases (X.Y.1, ...), which the Release PR workflow makes from that branch; fixes labeled `backport` on main are cherry-picked onto it. The older `release-*` branch is deleted with each minor release.
- CI syncs with each change also a host that the oldest release taken over (0.21.0) set up, besides the latest release and the newest development build (skew-test).
- CI reports how much of the program the tests run (coverage, in the run's summary).
- `sync` and `update` say what they do in fewer lines: a build is named by its version and commit (`0.22.0-DEV.10 (e574e50)`), the checks of a build are one line, settings that differ from the defaults are one line, repositories alike are said once, a line to paste is shown once for all the READMEs that need it, and with one host the last line is its result.
- `sync` shows what it does on a host as it shows its own plan: each step is one line that says how it ended, a step's own output is shown only when it failed (or with `--verbose`), and a runner that waits for its job says so while it waits. A host of this version writes its sync as events for the machine that runs `sync` to lay out (`host sync-follow --events`); a host of before is shown as before.
- `sync` shows the install of a build on a host in one line (`✓ installed; it works here after the switch`), with the install's and the update's own output only when it failed (or with `--verbose`); a host of this version says them as events (`host install --detach --events`).
- `doctor` and `status` are laid out like `sync`: a heading with the host and its version, then the sections; doctor's last line is its result (`✓ 40 ok, 1 warning, 0 failures`), and run over SSH both are laid out by the machine that asked (a host of this version says them as events; a host of before is shown as before). `status` names this machine's version in a heading of its own. `doctor --plain` is unchanged.
- `init` and the commands that drive a host over SSH (`add`, `remove` with `--host`) say what they do like `sync`: a heading, one line per step, and the last line with what was done and what to do next.
- Breaking: `runyard add` is what sync runs on a host; a person adds a repository to `serve` in `runyard.toml` and runs `runyard sync` (`add --reregister` stays, to register a runner again after GitHub deleted it).

### Added

- `job-network = isolated` (experimental, off by default): each runner gets a network of its own, out to the internet through NAT only. A job's `localhost` is its own, so the host's local services are out of its reach; a connection to a denied address fails at once instead of timing out, and the job's log lists what was refused.
- The notes of a release begin with the commands that install it (`runyard update`, then `runyard sync`), and those of a development build with `runyard update --dev`. `runyard update --dev <commit>` (its first 12 digits or more) installs the build only if it is that commit's; only the newest development build is kept.
- `sync` does all of it: when the configuration repository is only behind origin (nothing of its own), sync brings it forward (fast-forward) and says so; a newer runyard for this machine (on the line it is on: release or development) is planned first, installed after a yes (or with `--yes`), and the sync goes on with it.
- When the default branch has a commit whose development build is still being made, `sync` and `update --dev` wait for it (at most 15 minutes; Ctrl-C uses the newest published one) and say so, instead of installing the build before it.
- `sync --verbose` and `update --verbose` show what the plan sums up: each setting with its default and where it is declared, each repository, each check of a build.
- When a queued job keeps waiting while a runner of its repository is idle here, `status` and `doctor` name it and ask for a re-run, and the repository's next job says so in its log.
- Keep private: a host remembers every repository it has served, and `doctor` and `sync` warn when one has become public; `sync` says what to do before a repository leaves the declaration. `sync` suggests a `runyard CI | Do not publish` badge (black and yellow, with a padlock) for each README without it, in the style of its other badges, and until it is there the repository's jobs show a warning (README, Keep your repositories private).

### Fixed

- `doctor` no longer reports `/var/lib/runyard/.run-update.lock`, the lock that runyard's own update takes, as a file placed by no release.
- A development build run started for a commit the default branch has moved past is skipped as a whole (shown grey), instead of ending green without a build; `sync` does not take it for the newer commit's build.
- `sync` stops with nothing changed when it cannot tell whether a newer runyard is published for this machine, instead of going on as if there were none. It says when it cannot read a repository's README for the keep-private badge; a host says when its automatic update cannot read its own version, and when it uses the unit file built into the program because the release's copy cannot be read.
- While `sync` or `update --dev` waits for the default branch's development build, Ctrl-C, the 15-minute limit and an unanswered GitHub now stop it with nothing changed, instead of going on with an older build.
- `sync` and `update --dev` no longer take a build run that an earlier commit's checks started for the default branch's commit (it ends without building), and no longer take an unanswered GitHub request for a published build: they wait, try again, and say when GitHub does not answer.
- A runner could lose a job it had just taken when runyard-master moved its seat to another repository: the listener acknowledges a job seconds before it says "Running job" and starts Runner.Worker, and the check before the stop looked only at those. The job ran no step, and GitHub ended it about 10 minutes later. A listener whose log acknowledged a job request in the last minute now counts as busy, and a job cut off by a stop is always recorded and warned of.
- After a password typed for sudo on a host, `sync` went on one line down and to the right: `ssh -t` holds the terminal raw, so its lines now end in CR LF.
- A development build of the default branch that was cancelled (a job that found no machine in time) was taken as one that will not come, and its message said its checks had failed. `sync` and `update --dev` now wait for it as for one being made, up to 15 minutes; when a host gets an older build instead, the plan's update line names the commit and why.
- The newest development build was taken to be the first that GitHub lists, which is not always the newest (a build is made as a draft and published later); `update --dev`, `sync` and the hosts on `channel = "dev"` could take an older build, and dev.yml could delete the newest. The newest is now the highest version, and dev.yml keeps only the build it published.
- `sync` said a host was as declared, with `✓ installed; it works here after the switch`, when the update had not switched the build in (a job ran past the wait, a step failed, the update was stopped); it now compares the host's version with the build it installed, and says `still <version>: <build> was not switched in`, with exit code 1.
- `sync` showed the end of a line of a host's update output (or nothing of it), as it read the update's output from where an earlier update had ended.
- An idle runner is not taken offline for 2 minutes after a job of its repository is queued, as GitHub may be handing the job to it; before, only a runner that had come online or finished a job in the last 2 minutes was kept.
- `sync` no longer says twice where a host's update runs, and names the build it installs as a person reads it (`dev build 5426755 over runyard 0.22.0-DEV.1 (dad2e1a, dev build)`).

### Known issues

- GitHub sometimes keeps a queued job for a runner that never receives it, and cancels the job after a while as "not acquired by Runner of type self-hosted even after multiple attempts". The cause is not known; it has been seen when many jobs of one repository are queued at once. Re-run the job: it goes to a runner that is online. `status` and `doctor` name such a job after it has waited 10 minutes.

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
