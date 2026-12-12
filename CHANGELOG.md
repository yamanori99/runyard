# Changelog

All notable changes to runyard are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a breaking change raises the minor version). Only releases are listed; changes between releases are in the pull requests.

## [0.19.2] - 2026-12-13

### Fixed

- A runyard-master that hangs (stuck, not ended) is caught and restarted: the unit is `Type=notify` with `WatchdogSec=3min`, and runyard-master pings systemd after every stage of its loop. Before, only an end was noticed (`Restart=always`, and runyard-wreck checks only that it is active); a stuck loop would have kept seats, memory sharing and the network check still.
- The stages that wait on something else are bounded below the watchdog: a probe of the job network check is stopped after 25 s (it fails, so runners stay on standby, and it is tried again a minute later), and a look at GitHub's queued jobs starts no request after 50 s (curl also gives up connecting after 5 s); the rest waits for the next look.

## [0.19.1] - 2026-12-13

### Fixed

- OS maintenance never ran: it waits while unattended-upgrades installs updates, but it took the helper unattended-upgrades keeps running all the time (`unattended-upgrade-shutdown`, the same process name) for an installation. It now looks for an installation itself. `update` no longer says "unattended-upgrades is running" every time for the same reason.
- `doctor` wraps its text to the width of the terminal (else 100 columns), and a check whose name is longer than the name column starts its text on the next line. `--help` wraps to the terminal too.
- `doctor` shows what `runner version` and `runner follow timer` found, not "ok".
- Wording left from before 0.19: "job slot" is now "seat" everywhere (`doctor` and `status` say `seats held`); `doctor`'s `updates` check is called `reboot`; the CPU temperature no longer names the sensor it came from (it changed from run to run); the clock fallback says how far the clock was ahead of or behind GitHub instead of a signed number; messages no longer point to a troubleshooting document that runyard does not have.
- `update` suggests `runyard add` only on a host that has no runners yet.
- A job's memory is counted without the file cache the kernel drops first (memory.current less inactive_file, the working set): a job that reads many files no longer looks several GiB bigger than it is, which held seats back and would bring the last resort (M4) closer than needed.
- While free seats stay empty for lack of memory, disk or network, a runner on standby for 7 days still gets an idle runner's seat for a while, so that GitHub does not remove it after 14 days.
- runyard-master says why a free seat stays empty once for each kind of reason (memory, disk, network) and again after 10 minutes, not at every look; and it says how much a finished job used when it records it.

## [0.19.0] - 2026-12-12

### Changed

- The limit on jobs that run at once is kept by the seats alone. The job slots of before (a holder process per job and a lock file under `/var/lib/runyard/slots`) are gone: only a runner that holds a seat is online, so a job reaches only such a runner. The job-started hook still checks that its runner holds a seat, and refuses the job with the reason if it does not.
- The settings `slot-wait-seconds` and `pause-when-full` are retired: the update removes them from `/etc/runyard/runyard.conf`, `config set` refuses them, `doctor` warns while they are still there, and `sync` ignores them with a warning.
- The processes of runyard carry the name of their role, so that `ps`, `top` and the journal tell them apart: `runyard-master` (gives the seats, checks the job network, shares memory; was `runyard host balance`), `runyard-wreck` (starts what an interrupted update or a crash left stopped; was `runyard host recover`) and `runyard-clerk` (the job hooks). They are links to the program in each release. `host balance` and `host recover` are still accepted.
- The units are renamed to match: `runyard-balance.service` is `runyard-master.service`, `runyard-recover.service` and `.timer` are `runyard-wreck.service` and `.timer`.
- `sync` first fetches the configuration repository and stops, changing nothing, when the checkout is behind origin's default branch, has changes that are not committed, follows another branch, or when another branch of origin changes the declaration in a way the default branch does not have. It never pulls, merges, commits or pushes. `--no-fetch` skips the fetch.
- Memory: a heavy job keeps its room instead of being slowed or stopped for a job that came later. runyard-master learns how much each job uses (the most of its last 5 runs, by repository and job name, in `/var/lib/runyard/weights.json`). A runner goes online only if the running jobs, counted at the size they are known to grow to, leave a share for it, and an idle runner gives its seat up when they do not; the job then waits on GitHub, where waiting costs no job time. Workflows need no change: a job that is heavier than its share does not have to be split.
- Memory: M4 is the last resort. It stops a job only when the jobs' budget is nearly used up (the kernel would otherwise kill a whole job, its log too) and another job within its share waits for memory. Otherwise M3 only slows.
- What a finished job leaves behind (its processes in the runner's `job` cgroup that the listener did not start, such as a server a step left running) is ended by runyard-master 10 s after the job, and the journal names it.
- With a fixed `memory-per-job` whose shares together exceed the budget, fewer runners are online at once than `max-concurrent-jobs` (as many as the shares fit).
- `doctor` warns while the default route goes over Wi-Fi, and recommends a wired link.
- The job-started hook names runyard, its version and commit, and the host at the top of what it writes into the job's log.

### Upgrading

- `runyard update`, then `runyard update --host <host>`. The update removes the old units and starts the new ones, and removes the job-slot directories and the retired settings. `sudo runyard host rollback` to 0.18 puts the units of 0.18 back.
- If your declaration file sets `slot-wait-seconds` or `pause-when-full`, remove them.
- If `sync` stops because of the configuration repository, it says which git command fixes it.
- A job's weight is learned from its first run on 0.19; until then it counts at its share.

### Verification

- The real-systemd test (Ubuntu 26.04, systemd 259) runs the job hooks inside a runner's unit through the new entry points, and checks that a hook outside a runner's unit is refused. The renaming of the units during an update and the condition that skips the new units under a 0.18 release have not run on a real systemd.
## [0.18.3] - 2026-12-12

### Fixed

- The allocator stopped a job that ran alone. Each idle runner counted as holding its whole memory share, so when another runner went online (here after `max-concurrent-jobs` was raised from 3 to 4, which also lowered the share from 5.5 to 4.1 GiB), the running job's `memory.high` was brought down to the share. The job then waited for memory under its own limit, and that pressure was taken for other jobs waiting: after 30 s the allocator killed it, although no other job ran. Now an idle runner holds only the memory it uses, and a job is stopped only while another job, within its share, has itself waited for memory for 30 s (its own pressure, not the slice's).
- A stopped job left no reason in its log: the allocator killed Runner.Worker with the steps, so the log broke off, the steps that run always did not run, and the job-completed hook could not report. Now only the steps are killed (the job's cgroup is frozen, Runner.Worker is moved out, the rest is killed): the step fails with exit code 137, the following `if: always()` steps run, and the job-completed hook writes the reason into the log as an error annotation. `host stop-job` does the same.

### Upgrading

- `runyard update`, then `runyard update --host <host>`.

### Verification

- New property tests: a job that runs beside idle runners only is never stopped and never held below what it uses within the budget; a job is stopped only when another job within its share waits. A unit test replays the values of the stopped job. The real-systemd test (Ubuntu 26.04, systemd 259) checks that `host stop-job` kills the steps at once while the stand-in Runner.Worker sees exit code 137 and the listener stays online. The memory pressure itself is not reproduced there (no memory controller in the test container).

## [0.18.2] - 2026-12-12

### Fixed

- Jobs could not unpack tar archives with nested directories: `actions/checkout` and other steps failed in seconds with `Cannot mkdir: Function not implemented`. The runner unit of 0.18.0 set `RestrictSUIDSGID`, with which systemd refuses the `openat2` system call; GNU tar of Ubuntu 26.04 makes nested directories with `openat2` and does not fall back. The setting is removed. A set-user-ID file a job makes still gives its processes nothing (`NoNewPrivileges`), and the hooks remove it with the job's files.
- After an update, the allocator kept a failed network check of the previous release for 10 minutes, so the runners stayed offline that long. It now tries again at once unless the last check passed.
- `doctor` asks GitHub whether a repository is public once per repository instead of once per runner, and names GitHub's rate limit for requests without credentials (60 an hour per address) when it is used up; the `https` check counts api.github.com as reached then.

### Upgrading

- `runyard update`, then `runyard update --host <host>`. The update restarts the runners with the new unit.

### Verification

- The real-systemd test (Ubuntu 26.04, systemd 259) unpacks a nested tar archive in a runner's job; it failed with the setting and passes without it.

## [0.18.1] - 2026-12-12

### Fixed

- The check of what jobs may reach took the LAN as reachable on a real host, so no runner went online (fail closed). The access lists held; the check did not see it. It made a TCP connection and counted only "operation not permitted" as refused, but when the filter drops the SYN, the kernel retries it and the connection only times out. The check now sends a UDP datagram, which the filter refuses at once. It first sends one from a unit without the lists: if that is refused too, something else on the host refuses the address, and the check says it cannot judge the lists instead of passing.
- `doctor`'s `unexpected` reported the check's own short units as an unknown service (`run-p...`). They are now named `runyard-netcheck-*` and run in `runyard-system.slice`.
- `doctor` takes `netplan-wpa-<interface>.service` (`wpa_supplicant`), which netplan starts for a Wi-Fi interface, as part of a stock Ubuntu Server.

### Upgrading

- `runyard update`, then `runyard update --host <host>`. Runners go online once the allocator's next check passes (at its start), or at once with `sudo runyard host network-check`.

### Verification

- The refusal of the LAN is now tested against the real systemd 259 in the test container, which does apply the lists: the earlier "not verified" came from the same mistake in the check. A Wi-Fi host is not checked yet.

## [0.18.0] - 2026-12-12

### Upgrading

- `runyard update --host <host>` for each host, then `runyard sync --apply`: it registers each runner added before 0.18 again (`switch` in the plan, each only while idle) so that runyard keeps its version.
- Runners go online only after the host has tried out what jobs may reach (below). On a kernel that does not apply systemd's IP access lists, no runner goes online and `doctor` says why.
- The memory a job may use is now a protected share, not a fixed limit (below); `memory-per-job` keeps its meaning as the share.

### Added

- **Jobs reach the internet, not the LAN.** Each runner unit refuses the private, carrier-grade NAT, link-local, multicast and broadcast ranges and the host's own subnets, and allows localhost (systemd's IP access lists). Exceptions are declared with a reason (`allow-networks CIDR:reason`). The allocator tries the lists out in a unit of its own at boot and every 10 minutes; until that passes, no runner goes online (`doctor`: `job network`).
- **runyard keeps the runners' version.** Runners are registered with `--disableupdate` and systemd runs `Runner.Listener` directly (no `runsvc.sh`, no node). `runyard-runner-follow.timer` installs a new actions/runner hourly, checked against GitHub's SHA-256, on a canary first, and goes back on failure (`doctor`: `runner version`).
- **Memory is shared like CPU.** Each job keeps a share (`MemoryLow`) and may use what the others leave, up to the host's budget. The allocator starts a runner only when a share can be had, slows a job beyond its share when another needs its own, and stops only the job furthest beyond its share if the pressure lasts. Swap is limited to a quarter of the share.
- **The job apart from its runner.** Inside a runner's unit the job runs in a subgroup of its own. Running out of memory kills the whole job and leaves the runner online; `runyard host stop-job <unit>` ends a job by hand.
- **Thread defaults.** Jobs get `JULIA_NUM_THREADS`, `OMP_NUM_THREADS` and the like for the jobs expected beside them; a workflow's `env:` still wins.
- **Keeping every runner registered.** A runner on standby for 7 days gets a seat for a while, so that GitHub does not remove it after 14 days offline (`doctor`: `last online`).
- **What doctor looks for.** Processes, sudo rules, shared temporary files and the journal are sorted against what is expected; what the list does not name is reported, and what crosses a boundary fails (`doctor`: `unexpected`; declare services with `expected-services name:reason`). An hourly summary is kept for 7 days, and `doctor` reports what appeared and what keeps growing with no job. `pending updates` shows apt's updates and warns when OS maintenance or security updates stall.
- `status` and `doctor` say when a read token expires within 14 days.
- Hardened runner units: other users' processes, home directories, devices, kernel settings and the clock are out of a job's reach.

### Changed

- Runners without a seat are on standby with their unit stopped; one allocator starts them when a slot is for them (no process waits per runner). Turns go to repositories whose runners are all busy; on a simulated lab workload the mean wait of a job fell from about 76 to about 6 minutes.
- A runner goes online only while the disk has `min-free-gib` free.
- `runyard-recover.timer` starts the allocator again if it is not running.

### Not checked on a real host yet

The refusal of the LAN, the kernel's handling of a job that runs out of memory, the memory shares under load, and the registration with `--disableupdate` are tested against the real systemd 259 in a container that lacks the memory controller and cgroup BPF; see `docs/cli.md`, "Status of verification".

## [0.17.1] - 2026-12-12

### Fixed

- `runyard update` and `install.sh` find the latest release with GitHub's API. The redirect of `.../releases/latest` that they followed is cached, and right after the first release it still pointed to `.../releases`, so `update` could not tell the latest release (`--release v0.17.0` worked).

## [0.17.0] - 2026-12-12

The first release. runyard is experimental: see the README for what has and has not been checked on a real host.

### What runyard does

- Runs self-hosted GitHub Actions runners for private repositories on your own Ubuntu 26.04 hosts (the release behind `ubuntu-latest`), driven over SSH from your machine (Linux or macOS). Tokens come from `gh` on your machine; a host keeps no GitHub credential except an optional read-only token per owner.
- `sync` makes the hosts match a declaration file kept in a private repository of your own: it registers and removes runners, sets the repository variable `CI_RUNS_ON`, and, for organizations, manages a runner group open to selected private repositories only. It shows its plan first and runs on the hosts to its end.
- Runners are named after their repository (`owner/repo #n`), run as their own users without sudo in a systemd slice per repository, and are cleaned up after every job. Public repositories and pull requests from forks are refused.
- A host runs at most as many jobs as it is set to; the seats go to the repositories whose jobs are queued (with a read token) or by turns. Each job gets an even share of memory (MemoryMax and MemoryHigh), CPU and disk I/O.
- Updates drain the runners first and never cut a job; an interrupted update starts the runners again. Nightly OS maintenance does the same before it reboots.
- `status`, `doctor`, `config`, `token`, `os-update` and `scratch` show, check and adjust a host.

### Releases

- Your machine and the hosts install releases: `runyard update` installs the latest release over itself, `runyard update --host <host>` gives a host the release you run, and `--release vX.Y.Z` names one. An archive is used only if it matches `SHA256SUMS`, its build provenance verifies, and its program reports the release build of the tag; the hosts check it again and build nothing.
- Development builds only when asked for (`--dev`); `runyard --version` says `dev build` for them, and `doctor` warns about one on a host.
- Binaries: Linux x86-64 (statically linked with musl) and macOS on Apple silicon, with `SHA256SUMS` and a signed build provenance. `install.sh` installs one with the same checks.

[0.19.2]: https://github.com/yamanori99/runyard/releases/tag/v0.19.2
[0.19.1]: https://github.com/yamanori99/runyard/releases/tag/v0.19.1
[0.19.0]: https://github.com/yamanori99/runyard/releases/tag/v0.19.0
[0.18.3]: https://github.com/yamanori99/runyard/releases/tag/v0.18.3
[0.18.2]: https://github.com/yamanori99/runyard/releases/tag/v0.18.2
[0.18.1]: https://github.com/yamanori99/runyard/releases/tag/v0.18.1
[0.18.0]: https://github.com/yamanori99/runyard/releases/tag/v0.18.0
[0.17.1]: https://github.com/yamanori99/runyard/releases/tag/v0.17.1
[0.17.0]: https://github.com/yamanori99/runyard/releases/tag/v0.17.0
