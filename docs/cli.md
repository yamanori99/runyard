# runyard: the command

`runyard` is a single program (Rust; `runyard --version` prints the version and the commit it was built from, for example `0.17.0 (5d01644)` for a release and `0.17.0 (5d01644, dev build)` for any other build). It is also everything that runs on the host: the job hooks (`runyard hook job-started|job-completed`), the update (`host bootstrap`, `host update`), the drain, the maintenance timers (`host recover|clock|cleanup`), OS maintenance (`host os-update`), the seat gate of every runner unit (`host seat-wait`), the balancer (`host balance`) and the sync job (`host sync-run`). The files in `/opt/runyard/hooks/` and `/opt/runyard/maintenance/` are one-line entry points that run the program of the release in use. The `host` and `hook` subcommands are internal (hidden from `--help`). Shell is left only where it cannot be avoided: `host/install-cli.sh` builds the program (stage 0), actions/runner's own `installdependencies.sh`, and the apt commands the program runs.

| Command | What it does |
|---|---|
| `runyard sync [--file F] [--apply [--yes]] [--follow \| --cancel]` | from your machine: makes the hosts match your declaration file ([sync.md](sync.md)). Without `--apply` it only shows the plan |
| `runyard init --host <host> [--repo-url URL] [--verbose]` | from your machine: sets up SSH key login if needed (`ssh-copy-id`), clones or updates runyard's source in `/opt/runyard/src` (from `--repo-url`, by default the origin of your own checkout) with your ssh-agent forwarded for that step only (GitHub's host keys taken from `https://api.github.com/meta`), builds the program and runs its bootstrap (`host/bootstrap.sh`), then `runyard doctor` |
| `runyard update [--release vX.Y.Z] [--all]` | on your machine (macOS too): installs the latest release (or the one named, also an older one) over this command, after checking the archive against the release's `SHA256SUMS`, its build provenance (`gh attestation verify`) and its `--version`; nothing is replaced if a check fails. `--all` then updates every host of your declaration file to that release and runs `sync --apply` (plan shown, one question; `--no-sync` skips it) |
| `runyard update --dev [--repo-dir DIR] [--all]` | a development build instead: `git pull --ff-only` in your checkout (`--repo-dir`, else `$RUNYARD_DIR`, else `~/runyard`), `cargo install` if the command was built from another commit, and a note when actions/runner has a newer release than `host/runner.lock` pins |
| `runyard update --host <host> [--full] [--force] [--job-wait 1h] [--verbose]` | gives the host the release this command is (a development build refuses, unless `--dev`): the host's checkout goes to the release's tag; if the host has not applied that commit yet (or with `--full`), the release's Linux archive, checked here, is copied to the host, where `host/install-cli.sh --prebuilt` checks it again and installs it, and the bootstrap runs as the unit `runyard-update` on the host (it does not depend on your SSH session) with its output shown; then `doctor`. With `--dev`, the host takes the head of the default branch and builds it. See "Updating without disturbing CI" |
| `runyard update --host <host> --follow` / `--cancel` | shows the update that is running on the host (or the last result) / stops it; a stopped update starts the runners again before it ends |
| `runyard add <owner>/<repo> [--count N] [--labels a,b]` | registers N runners for the repository (default: `max-concurrent-jobs`), each with its own user and directory, installs their services from root's own template, starts them and checks that each is still running 5 s later (showing its journal if not). Idempotent: run again, it adds the missing runners, or with a smaller `--count` removes idle ones (busy ones are left and named). One registration token serves all of them. The runners are named after the repository (below); `--instance`, from before 0.10, is ignored with a warning |
| `runyard start [REPOSITORY or INSTANCE ...]` | enables and starts the services of the named repositories or instances (all if none) and checks that they stay up |
| `runyard status [--jobs N] [--json] [--verbose]` | one line per repository: its runners, their services, what they do (busy with which job, offline while waiting for a seat) and the last finished job; `--verbose` lists each runner. Also free disk and memory, the job slots, OS maintenance and jobs cut off by a stop |
| `runyard doctor [--offline] [--verbose] [--plain]` | checks OS release, config and hooks (root-owned, identical to the checkout), runner package, disk, memory, CPU temperature, network to GitHub, clock sync, pending reboot, unattended-upgrades, cleanup timer, each instance (registered, service active, hooks in `.env`, no sudo), leftover tool caches of 1 MiB or more in admin homes, and leftover scratch directories |
| `runyard remove <repository or instance> [--purge] [--yes]` | stops the runners the safe way (an idle runner is frozen, checked again and stopped; a busy one is named and, without `--yes`, left alone), uninstalls their services and unregisters them; `--purge` also deletes their users and files. A runner whose service and registration are already gone (shown as `(removed)` in `status`) only needs `--purge` |
| `runyard os-update [--job-wait 1h]` | OS maintenance now instead of in the nightly window (see "OS maintenance") |
| `runyard config list \| get <key> \| set <key> <value>` | shows or changes the host's settings in `/etc/runyard/runyard.conf`: `max-concurrent-jobs` (0-16, 0 = no limit), `slot-wait-seconds` (0-3600, default 60), `min-free-gib`, `pause-when-full` (on/off: seats), `memory-per-job` (auto, off or a size such as 6G; see "What a job gets"), `labels` (the host's runner labels for runners added from now on), `allow-networks` and `expected-services` (see "What doctor looks for"), `os-update` (on/off), `os-update-window` (HH:MM-HH:MM, UTC), `os-update-days` (daily or a list such as sat,sun), `os-update-offset` (auto or minutes). Values are checked; the file is replaced in one rename and keeps its owner and mode. Nothing is restarted and running jobs are not affected; a lower `max-concurrent-jobs` takes idle runners offline first (see "Seats"). Do not edit the file by hand; `doctor` fails on unknown or invalid lines. With `sync`, declare the settings in your declaration file instead. Example: `runyard config --host node-alpha set max-concurrent-jobs 3` |
| `runyard scratch [--keep] [-- COMMAND ...]` | opens a shell (or runs a command) with `HOME`, `JULIA_DEPOT_PATH`, `XDG_*`, `CARGO_HOME`, `RUSTUP_HOME`, `PIP_CACHE_DIR`, `UV_CACHE_DIR`, `GOPATH`, `TMPDIR` and similar pointed into a fresh directory under `/var/tmp`, and deletes that directory on exit |

`add` refuses a public repository (checked with `gh` on your machine and again on the host, where GitHub answers a request without credentials with 200 only for a public repository): anyone can open a pull request from a fork there, and GitHub-hosted runners are free for public repositories. If the visibility cannot be determined (GitHub unreachable, or its limit of 60 requests an hour per address), `add` refuses as well. `--allow-public` overrides both. `doctor` reports a runner whose repository is public as a failure. To take such a runner out: `runyard remove --host <host> <instance>`.

`runyard remove --host <host>` also takes care of the repository variable `CI_RUNS_ON`: while it points at your runners, the repository's jobs wait for one of them (GitHub keeps them queued for up to 24 hours). If GitHub reports no self-hosted runner left on the repository, `remove` deletes the variable, so its jobs go to GitHub-hosted runners again; if others remain, it keeps the variable and says so. `remove` warns when the runner is running a job, because removing it cancels that job.

Every `doctor` check is one of `OK`, `WARN`, `FAIL`, `UNKNOWN` (could not be determined, with the reason) or `SKIP`. The exit code is 1 if any check failed. `status` exits with 1 if any instance's service is not active (a service stopped by an update in progress does not count).

## Durations

`--job-wait`, the longest wait for running jobs (`update`, `init`, `os-update`, `sync`, `host rollback`), takes `90`, `90s`, `30m`, `6h` or `1h30m`; a bare number is seconds. The names of before 0.13, `--drain-timeout` and `--wait-timeout`, still work.

## Output

On a terminal, `doctor` groups its checks into System, Resources, Network, Time and Runners, folds the checks of a healthy runner into one line, and ends with one summary line (`12 ok · 1 warning · 0 failures`). `--verbose` shows every check; `--plain` prints one fixed-format line per check (`[OK     ] name  detail`) and a `summary:` line, for scripts and logs. `status` colours the service and state columns part by part, by meaning: green for what is working (a running service, a job in progress), no colour for what is normal or waits on purpose (an idle runner, a runner offline waiting for a seat), yellow for what deserves a look (a job waiting for a slot, a job cut off, a failed or cancelled job, a stop for an update) and red for what is broken (a service that should run and does not, a frozen runner). `doctor` uses the same colours for OK, WARN and FAIL.

The bootstrap (and so `init` and `update`) prints one line per step with its duration, and a spinner while a step runs. The full output of every step goes to `/var/log/runyard/bootstrap-<UTC time>.log`; when a step fails, the end of that step's output is shown with the path of the log. `--verbose` shows everything as it happens.

Colours are used only on a terminal and never when `NO_COLOR` is set or `TERM=dumb`. The marks `✓ ✗` and the spinner need a UTF-8 locale; elsewhere (including the bare Linux console) they become `ok`, `XX` and `| / - \`.

## Updating without disturbing CI

`update` (and `init` on a host that already has runners) never replaces anything a running job uses:

1. Steps that only add things (apt packages, `gh`, the clock, the disk, the runner download, the program) run while the runners keep working.
2. Then the runners are drained. Runners without a job are stopped at once (safely: frozen, checked again, thawed, stopped), and busy runners as soon as their job ends; no runner takes a new job once the drain has begun, so the drain lasts as long as the longest job already running, however busy CI is. A job is running while the runner's `Runner.Worker` process exists. The drain prints which runner it waits for and its job once, and again only when that changes or every 5 minutes. Jobs that arrive while the runners are stopped wait on GitHub.
3. The program, the hook and maintenance entry points and the service drop-ins are switched to the new release (staged and checked before the drain). This takes seconds.
4. Every enabled runner service is started and checked to be active 5 s later.

The drain waits at most `--job-wait` (default `1h`; also `30m`, `90s` or plain seconds). On timeout nothing is forced: the runners stopped so far are started again and the update stops with a message. `--force` stops busy runners at once, which cancels their running jobs.

### Interrupting an update

The rule: **every enabled runner is running again when an update ends, however it ends.** Each point below is covered by `tests/interrupt.rs` or `tests/run_update.rs`.

- `runyard update --host <host>` does not run the update in your SSH session. `host/run-update.sh` builds the program and has it start its bootstrap as the transient systemd unit `runyard-update` and only shows its output (`/var/log/runyard/update.out`). **Ctrl-C or a lost connection ends the view, not the update**; the update goes on and starts the runners again. `update --follow` shows it again; `update --cancel` stops it.
- When the bootstrap itself is stopped (`update --cancel`, `systemctl stop runyard-update`, or Ctrl-C / hangup when it was started by hand), it first stops the step that is running (the step's commands run in their own process group, which gets SIGTERM and after 10 s SIGKILL) (so a drain that is still waiting cannot stop a runner afterwards), then start every runner again, and say what happened.
- When it dies without a chance to clean up (SIGKILL, power loss), the state stays in `/var/lib/runyard/maintenance/` (`state` with the PID of the update, `drained` with the stopped units). `runyard-recover.timer` (1 minute after boot and every 2 minutes) sees that the recorded update no longer exists and starts the runners. Meanwhile `status` prints `INTERRUPTED UPDATE` and exits with 1, and `doctor` reports a failure. `sudo runyard start` does the same at once and clears the state.
- The next update takes such leftovers over (also those of the older version, which kept its state in `/run/runyard/`): it does not wait for anything, replaces the files and starts the runners at its end.

Before anything is changed, an update checks free disk space, name resolution and HTTPS to GitHub, and the state of dpkg; downloads are retried with backoff; apt waits for another apt instead of failing on its lock. The program, its entry points and the runner service drop-in are installed as one release under `/opt/runyard/releases/` and switched with a single rename; if the runners do not start with the new release, the previous one is switched back and they are started again. Every case considered, with how it was checked, is in [failure-modes.md](failure-modes.md).

Between the check that a runner is idle and its stop, GitHub may hand it a new job (seen on a real host: the job never got past step 0). So every stop (drain, a seat given up, remove) goes: check idle, freeze the runner's cgroup (`systemctl freeze`), check again (a `Runner.Worker` process, or a job the runner logged as started in its current run and not as finished), and only then stop; if a job came in, the runners are thawed and the drain waits for it. A job that still slips in during the stop itself is named in the output and recorded in `/var/lib/runyard/maintenance/cancelled`, and `status` shows the last ones, so that it is re-run instead of being found later. `tests/drain.rs` covers both cases; a frozen runner left by a killed process is thawed by the next update, the recover timer or the balancer.

`sudo runyard host rollback [--job-wait 1h]` on the host returns to the previous release the same safe way: drain, switch back in one rename, turn off services whose entry point that release lacks, start the runners.

`update --host` skips the bootstrap (and so the drain) when the host has already applied the checkout's commit (recorded in `/opt/runyard/bootstrapped-commit` after a successful run); it then only runs `doctor`. `--full` runs it anyway.

## Limit on concurrent jobs: seats and slots

A host runs at most `max-concurrent-jobs` jobs at the same time, over all its runners (default 2; `0` = no limit). Set it per host in your declaration file (`sync`), or with `runyard config set max-concurrent-jobs N`; nothing is restarted.

**Seats.** GitHub gives a job to any idle runner whose labels match; it does not know how busy a host is. If a job reaches a runner of a full host and waits there, the wait uses up the job's `timeout-minutes`. So the host keeps only as many runners online as jobs may run: each runner unit first takes one of `max-concurrent-jobs` seats (`ExecCondition=+... host seat-check %n`). Without a free seat the start is skipped, which systemd does not count as a failure, and the runner stays on standby: its unit is stopped and nothing of it runs or waits (0.18; before, each runner waited in its `ExecStartPre`). A runner on standby is offline on GitHub, which then sends the jobs to other hosts, or keeps them queued on GitHub, where waiting costs no job time. The allocator, `runyard-balance.service`, is the only process that waits: it starts a runner on standby when a seat is for it. `status` shows such a runner as `offline, waiting for a seat`; `doctor` reports it as OK.

- **Seats go where jobs wait** (0.9). With a read token for the repositories' owner on the host (`runyard token set OWNER --host <host>`), the balancer asks GitHub every 15 s which jobs are queued for each repository with runners on the host, and counts the jobs those runners could take (every label the job asks for is one of theirs). A seat then moves only to a repository with more queued jobs than idle runners online, and only from an idle runner whose own repository does not need it. With nothing queued, seats stay where they are. A runner that came online less than 10 s ago keeps its seat, so that it is handed the job it came for. `status` shows the queued jobs per repository (`seats: to the repositories whose jobs are queued ...`).
- Without a token for every owner, or when GitHub cannot be asked (network, a rejected or expired token, the rate limit), seats go by turns, as below, and `status` says why. A missing token is not a problem (`doctor` OK); a token GitHub refuses is (`doctor` WARN). See "Read tokens" below.
- A free seat goes first to the repository with the fewest runners online, then first come, first served. The allocator keeps the seat for the runner it starts (`/run/runyard-seats/grant.<unit>`), so that a runner started by hand meanwhile does not take it.
- **Turns** (without the demand; 0.18). What the host shows stands in for the demand. While runners are on standby and every seat is taken, the online runner that has had no job longest (at least `RUNYARD_SEAT_DWELL`, 30 s) gives its seat to a runner on standby of a repository whose runners online all have a job (it likely has more queued), or of a repository with no runner online once its runners have been on standby for 5 minutes (it may have jobs nobody sees). A repository with an idle runner online gets no seat. Before 0.18, turns went to the repository with the fewest runners online, busy or not; on a simulated lab-like workload (`cargo xtask sim`) that left a job waiting about 76 minutes on average, against about 6 minutes now. It is stopped the safe way of the drain (freeze, check again, stop), so a runner handed a job in that moment keeps it, and goes on standby; the seat goes to the runner the allocator named. A stop is an ordinary service stop: the runner ends its session with GitHub and starts a new one when its turn comes; its registration is untouched.
- **Keeping every runner registered** (0.18). GitHub removes a self-hosted runner that has not connected for 14 days, and a runner of a quiet repository could stay on standby that long. The allocator records when each runner was last online (`/var/lib/runyard/seen/`); a runner on standby for 7 days gets the seat of an idle runner (one whose repository has no job queued for it), with or without the demand, and goes online for a while. A runner with a job is never stopped for it. `doctor` (`last online`) warns at 10 days offline and fails at 12.
- **Disk space** (0.18). A runner goes online only while the disk under the runners' root has `min-free-gib` free, the space the job-started hook requires; otherwise the slot waits and the allocator's journal says why once.
- **The allocator itself** (0.18). It is the only one that brings runners on standby online, so `runyard-recover.timer` (every 2 minutes) starts it again when it is enabled but not running outside an update or OS maintenance, and says so in its journal.
- **Changing the limit.** Raising it lets the allocator start runners on standby at once. Lowering it takes idle runners offline one by one, longest idle first; a runner with a job keeps its seat until the job ends. No job is cut.
- While an update or OS maintenance runs, no seat is given and nobody takes turns. `pause-when-full off` turns seats off (every runner stays online).

**What a job gets.** The host divides what jobs cannot share, and enforces it with the cgroup of the runner unit; a workflow asks for nothing and cannot exceed it.

- **Memory** (`memory-per-job`, default `auto`). Memory is shared like CPU, with a share each job keeps (0.18). The jobs' budget is the host's memory less a reserve for the OS and the runners themselves (an eighth, at least 1 GiB, at most 4 GiB); each job slot's share is the budget / `max-concurrent-jobs` (20 GiB and 3 slots: 17.5 GiB, 5.8 GiB each). A job may use more than its share while the other jobs do not need theirs, up to the whole budget. The allocator (`runyard-balance.service`) keeps to four rules: (M1) a runner goes online only if the free memory, plus what running jobs use beyond their shares, covers a share, otherwise the slot waits and the journal says why; (M2) a job may grow into what the others neither use nor keep as their shares; (M3) when another job needs its share, the `MemoryHigh` of a job beyond its share comes down step by step, to its share at the lowest, so the kernel reclaims from that job and it is slowed, not stopped; (M4) only if the jobs keep waiting for memory (pressure above 10 % for 30 s) while a job within its share runs, the job furthest beyond its share is stopped (its processes, not the runner) and the journal says why. A job within its share is never slowed or stopped for another. Each runner gets its share as `MemoryLow`, the budget as `MemoryMax`, and a quarter of its share as `MemorySwapMax`. The job-started hook prints the share and the ceiling into the job's log, and the job-completed hook says `OUT OF MEMORY` when the kernel killed a process of the job. Set a size (`6G`, `4096M`) for the share whatever the host has; `doctor` warns when the shares together exceed the host's memory. `off` divides nothing (each runner may then use up to 85 % of the host). Without a limit on concurrent jobs (`max-concurrent-jobs 0` or `pause-when-full off`) there is nothing to divide by, and `auto` sets no share. Before 0.18 the share was a fixed limit (`MemoryMax`).
- **The job apart from its runner** (0.18). Inside a runner's unit, systemd starts the listener (the runner's connection to GitHub) in a subgroup `listener`, and the allocator moves whatever the listener starts (Runner.Worker and all of the job's processes, also those that left their parents) into a subgroup `job`, within 2 s. When the kernel kills for lack of memory, it kills the job, all of it (`memory.oom.group`), and the runner stays online and reports the job as failed (`OOMPolicy=continue`; before, systemd stopped the whole unit). The listener's memory is protected from reclaim (256 MiB, `memory.low`) while its job uses the rest of the share. M4 stops a job by killing `job`. `sudo runyard host stop-job <unit>` ends a runner's job by hand the same way. The job can change none of it (the cgroup files are read-only inside the unit, and `job` belongs to root).
- **CPU and disk I/O** can be shared, so they are: every runner unit has the same `CPUWeight` and `IOWeight`. A job alone may use every core and the whole disk, and jobs that compete get even shares. No hard cap is set, because a cap leaves cores idle whenever the host is not full. How evenly disk I/O is shared depends on the kernel's I/O scheduler of the disk.
- **Tasks**: at most 4096 per runner (`TasksMax`), so a fork bomb in one job does not take the others down.
- **Threads** (0.18): tools that start one thread per CPU (Julia, OpenBLAS, OpenMP, MKL, Rayon, CMake) would make jobs side by side run many times more threads than the host has. When a runner takes its seat, it gets `JULIA_NUM_THREADS`, `JULIA_CPU_THREADS`, `JULIA_NUM_PRECOMPILE_TASKS`, `OPENBLAS_NUM_THREADS`, `OMP_NUM_THREADS`, `MKL_NUM_THREADS`, `RAYON_NUM_THREADS` and `CMAKE_BUILD_PARALLEL_LEVEL` in its environment: the logical CPUs divided by the jobs expected at once (those online, at least half the job slots), rounded up. A host with 8 logical CPUs and 3 slots gives 4, or 3 with 3 runners online. These are defaults in the runner's environment: a value the workflow sets in `env:` wins. The value is fixed when the runner goes online; CPU time is still shared by weight whatever a job runs. The job-started hook prints it. `MAKEFLAGS` is left alone (it changes how `make` runs, not only how fast).
- The limits are set when a runner takes its seat (`systemctl set-property --runtime`, by `host seat-check`), from the settings at that moment. A change applies to a runner the next time it takes a seat; a job that is running keeps what it has.
- `status` and `doctor` show the share as `per job`. Not divided: disk space (jobs are refused below `min-free-gib`, and everything a job wrote is removed after it) and network bandwidth.

**What a job may reach** (0.18). Jobs reach the internet (GitHub, package registries, anything public) but not the local network: not the hosts, printers and services of the LAN the runner host sits on, which a workflow, a dependency or a pull request could otherwise probe. systemd enforces it on each runner unit (`IPAddressDeny`/`IPAddressAllow`, in the kernel for every socket of the unit's processes); the workflow asks for nothing and cannot lift it.

- Refused: the private ranges (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, fc00::/7), the carrier-grade NAT range 100.64.0.0/10, link-local addresses (169.254.0.0/16, fe80::/10, which includes cloud metadata services), multicast and broadcast, and every subnet the host is directly connected to, whatever its addresses. Allowed: localhost (127.0.0.0/8, ::1), so that a job may run a test server of its own.
- **Exceptions** are declared with a reason: `runyard config set allow-networks 192.0.2.10/32:license-server,198.51.100.0/24:build-cache` (or `allow-networks` in the declaration file). Each entry is `CIDR:reason`; the reason is at least 3 characters of letters, digits, `.`, `_` and `-`, and is written next to the address in the unit's drop-in, so that a reader of the host sees why it is open. `/0` is refused. `none` (the default) allows nothing. `config set` tries the new lists out at once; a runner already online gets them when it next goes online.
- **Fail closed.** A kernel without cgroup BPF would let systemd accept these settings and enforce nothing. So the allocator tries them out: at boot, every 10 minutes, and when the settings change (`sudo runyard host network-check` runs it now), it writes the lists to `/etc/systemd/system/runyard-runner@.service.d/network.conf` (and to each older runner unit), starts a short unit of its own with the same lists, and requires a UDP datagram to a refused address (the default gateway) to be refused with "operation not permitted" and one to localhost to go out. (A TCP connection would not show it: when the filter drops the SYN, the kernel retries and the connection only times out, as it would against a host that ignores the port.) A unit without the lists sends the same datagram first; if that is refused too, something else on the host refuses it, the check cannot judge the lists, and it fails. Until that passes after boot, and whenever it fails, no runner takes a seat: they stay on standby, offline on GitHub, and `status` and `doctor` (FAIL) say why. `doctor` shows the result as `job network`, with the exceptions.

**The runner's unit is hardened** (0.18): besides `NoNewPrivileges` and `PrivateTmp`, a job cannot see other users' processes (`ProtectProc=invisible`), read other home directories (`ProtectHome`), write to `/usr`, `/boot` or `/etc` (`ProtectSystem=full`), use devices other than the pseudo devices (`PrivateDevices`), share IPC with other units (`PrivateIPC`), change kernel settings, modules, the kernel log, cgroups, the clock or the host name, or ask for real-time scheduling. `RestrictSUIDSGID` is not set (0.18.2): with it systemd refuses `openat2`, and GNU tar of Ubuntu 26.04 then cannot make nested directories (`Cannot mkdir: Function not implemented`, seen in `actions/checkout`). A set-user-ID file a job makes gives its processes nothing (`NoNewPrivileges`), and the hooks remove it with the job's other files. `/proc/meminfo` and `/proc/cpuinfo` stay readable, since tools size themselves by them.

**Slots.** Seats make it rare, but a job can still reach a runner while every slot is in use (in the moment a runner comes online as another takes a job). The job-started hook then waits for a slot at most `slot-wait-seconds` (default 60) and, if none becomes free, refuses the job with the reason and "Re-run the job", instead of using up its `timeout-minutes`.

- A slot is a lock (`flock`) on `/var/lib/runyard/slots/slot-<n>`, held by a small process that lives exactly as long as the job's `Runner.Worker`. So a slot cannot leak: it is freed by the job-completed hook, and without it (crash, cancel, service stop, reboot) within 5 s of the worker's end.
- Waiting jobs get the slots in order of arrival, over all repositories.
- `doctor` shows the limit, the slots in use and by whom, the seats, and warns if a slot is held by anything that is not a job's holder.
- Each runner service has the same `CPUWeight`, so running jobs share the CPU equally.

## Read tokens

`runyard token set OWNER --host <host>` stores a read token for a user or organization on the host, so that the balancer can see which jobs are queued (above). You are asked for it on your machine (without echo); it travels over SSH in a private file that the host deletes after reading, and is kept in `/etc/runyard/tokens/OWNER` (root only, mode 0600). The command then tries it on every repository of that owner with runners on the host.

Create one fine-grained personal access token per owner at <https://github.com/settings/personal-access-tokens/new>:

- Resource owner: the user or organization.
- Repository access: all repositories of the owner (then the host also notices private repositories whose jobs wait for runners it does not have yet, `status`: "repositories without runners"; [sync.md](sync.md)), or only the repositories the host serves.
- Permissions: Actions, read-only. Metadata, read-only, is added by GitHub itself. For an organization served as a whole ([sync.md](sync.md)), also the organization permission Self-hosted runners, read-only, so that the host can see which repositories the runner group `runyard` selects. Nothing else.
- An expiry. GitHub says with every answer when the token expires (`github-authentication-token-expiration`); from 14 days before, `status` and `doctor` say which owner's token expires when (0.18). When GitHub stops accepting the token, `doctor` warns and seats go by turns until a new one is set.

What a leaked token allows: reading the owner's workflow runs and their logs. It cannot register or remove runners, change settings or push code. The tokens that can (registration, removal) stay on your machine, in `gh`.

`runyard token list --host <host>` shows the owners with runners on the host and whether their tokens work; `runyard token remove OWNER --host <host>` deletes one. The host makes about two to six requests per repository every 15 s, and every 5 minutes one request per 100 repositories of the owner and two per repository without a runner here; with three repositories served and thirty others that is well under GitHub's 5,000 requests an hour per token. After the rate limit is used up the host waits 10 minutes before asking again.

## Several runners per repository

A runner takes one job at a time, so a repository with one runner runs its matrix jobs one after another. `add` therefore registers several runners for a repository: by default as many as `max-concurrent-jobs`, so that a repository alone can use the whole host; seats keep the total online in check when several repositories are busy. `--count N` sets another number, and running `add` again with a new `--count` scales up or down (down: idle runners only).

- **Names come from the repository** (0.10); nothing is named by hand, and the same repository, number and host always give the same names. For runner 2 of `example/WeatherModel.jl` on `node-alpha`:

  | where | name |
  |---|---|
  | `status --verbose`, `doctor`, `sync` | `example/WeatherModel.jl #2` |
  | GitHub (the repository's runner list) | `node-alpha-2` |
  | systemd | `runyard-runner@example.WeatherModel.jl.2.service` (one template, `runyard-runner@.service`) |
  | slice (`systemd-cgls`) | `runyard.slice/runyard-example_WeatherModel_jl_<hash>.slice` (a dash would be a level, so other characters become `_`, and a short hash keeps the name unique when that loses something) |
  | Linux user | `ry-weathermodel-jl-<hash>-2` (at most 32 characters; `ps` shows about 8, so the prefix is short) |
  | directory | `/srv/runyard/example.WeatherModel.jl.2` |

  `runyard host names <owner>/<repo> <n>` prints them. `start`, `remove` and `status` take `owner/repo` (all its runners) or `owner/repo#n` (one).
- The labels are `self-hosted`, `Linux`, `X64` and the host's labels (`labels`, default `lab`). None of them names the host or the repository, so `CI_RUNS_ON` (`["self-hosted","Linux","X64","lab"]`) is the same everywhere, and adding a host needs no change to any workflow or variable.
- **From 0.9 and before.** Runners added before 0.10 keep their names (`gha-<name>`, `actions.runner.lab-<name>.service`) and keep working. `runyard update --all` updates the hosts and then runs `sync`, which adds the runners under their new names (tokens from `gh` on your machine) and removes the old ones once each is idle; seats are shared, so the limit on concurrent jobs holds throughout. Delete `instance = ...` from your declaration (it is ignored, with a warning).

## The runners' version

Runners added by 0.18 or later are registered with `--disableupdate`: they do not update themselves, systemd runs their listener directly, and runyard keeps their version. `runyard-runner-follow.timer` checks hourly for a new actions/runner, downloads it once, checks its SHA-256 against the one GitHub publishes, and moves each idle runner to it (the first one is tried out; a version it fails with is never used). Nothing is asked of you. `doctor` shows the versions (`runner version`); it warns while runners are behind and fails if GitHub turned one away as too old. `sudo systemctl start runyard-runner-follow.service` runs the check now.

Runners registered earlier keep updating themselves; the next `runyard sync --apply` registers them again under the same names (each only while idle), shown in its plan as `switch`. Without a declaration file, `runyard add <owner/repo> --host <host>` does the same.

## OS maintenance

`runyard-os-update.timer` checks every 15 minutes whether this host's turn has come: by default every night in the window 18:00-21:00 UTC, the hosts 20 minutes apart when their names end in a Greek letter (`node-alpha` at the start, `node-beta` 20 minutes in, ... `node-zeta` 100 minutes in; other names get an offset from a hash), once per window. Then:

1. `apt-get update`, a dpkg consistency check, and a simulated `full-upgrade`. Nothing to do: recorded, runners untouched.
2. The runners are drained like in an update, but only until the window ends. A job that runs past the end is not cut off: the runners are started again and that night is skipped (recorded as `skipped`).
3. `apt-get full-upgrade` (non-interactive, keeping changed configuration files).
4. A reboot only if `/var/run/reboot-required` exists. The runners stay stopped until the reboot; after the boot `runyard-recover.timer` starts them, checks that every enabled runner is running and records the result. If the reboot does not happen within 10 minutes, the runners are started again and the cycle is recorded as failed.

It needs no GitHub credentials. unattended-upgrades keeps installing security updates daily, but `bootstrap` sets its `Automatic-Reboot` to false (a reboot by it would not wait for jobs; `doctor` fails if it is on) and the cycle waits while unattended-upgrades runs instead of fighting it for the dpkg lock. needrestart only lists services to restart and never restarts a runner service. Firmware (fwupd) is left to the administrator. `status` shows the plan and the last result; `doctor` checks the timer, the last result and the unattended-upgrades setting. `runyard os-update --host <host>` runs a cycle now (`--job-wait`, default `1h`).

## What doctor looks for (0.18)

Besides the failures it knows (a frozen runner, an interrupted update, a wrong clock, ...), `doctor` assumes leaks nobody thought of. It sorts everything it sees against a list of what is expected on the host (`unexpected`): what the list does not name is reported as unknown (WARN) and named, never passed over; what crosses a boundary runyard keeps fails.

- **Processes**, by their cgroup and user. Expected: kernel threads and PID 1; administrators' sessions (`user.slice`); runyard's own units (`runyard-system.slice`); a runner user's processes inside its runner unit; the services of a stock Ubuntu Server and systemd's own. A service besides those is unknown until it is declared with a reason: `runyard config set expected-services docker:image-builds,cups:lab-printer` (or `expected-services` in the declaration file). A runner user's process outside the runners' units (where none of their limits, sandbox or network lists apply) fails.
- **sudo rules** (`/etc/sudoers`, `/etc/sudoers.d`) that name a runner user or group fail. Run `doctor` with sudo to read them.
- **Files in the shared `/tmp` and `/var/tmp`** owned by a runner user are unknown: jobs have a `/tmp` of their own.
- **The journal**: a runyard unit or runner that wrote more than 200 lines in the last hour, any other unit more than 5,000, and a journal at 80 % of journald's default limit (10 % of its file system, at most 4 GiB).
- **Over time.** `runyard-recover.timer` keeps a summary of each hourly look for 7 days (`/var/lib/runyard/inventory/`): what was found, the jobs running, and amounts that should not grow by themselves (entries in `/tmp` and `/var/tmp`, the journal, swap, the space used where runners work, pending security updates). `doctor` reports what appeared since the previous look, and an amount that grew at each of the last 6 hourly looks while no job ran.
- **Pending updates** (`pending updates`): apt's updates and how many are security updates (update-notifier's `apt-check`), for information. WARN when OS maintenance has not succeeded for 7 days, or security updates have waited for a week (unattended-upgrades may be failing). Firmware updates are left to the administrator (`fwupdmgr update`, with someone at the machine); doctor does not ask fwupd, which would start it.

## From a freshly installed host to running runners

On a host with a fresh Ubuntu Server (the release behind `ubuntu-latest`) that you can reach with `ssh <host>`, and `runyard` built on your machine (see Installing):

```sh
runyard init --host node-alpha
runyard sync --apply          # after adding the host to your declaration file
```

`init` asks for the admin user's password at most twice: once for `ssh-copy-id` (only if key login is not set up yet) and once for sudo. The bootstrap installs packages (including avahi, so the host answers as `<name>.local`), `gh`, the runner package, hooks, cleanup and maintenance timers, time zone UTC, hardware clock in UTC, network time with an HTTPS fallback timer, `/` extended to the whole disk (LVM), console bell off, unattended upgrades, and the program itself (built with a temporary Rust toolchain that is deleted afterwards). Without a declaration file, `runyard add --host <host> <owner>/<repo> --set-runs-on` registers runners directly.

To bring your machine and every host up to date later:

```sh
runyard update --all
```

## Two ways to run it

**On the runner host** (as the admin user, with sudo for everything except `scratch`):

```sh
sudo runyard add example/paper-2026
sudo runyard status --jobs 5
sudo runyard doctor
runyard scratch
```

The registration token is taken, in this order, from `--token-file`, from `gh` signed in as the sudo user (normally not the case: the hosts keep no GitHub credentials), or from a hidden prompt where you paste the token shown on the repository's "New self-hosted runner" page.

**From your own machine with `--host`** (with `gh` signed in there):

```sh
runyard add --host node-alpha example/paper-2026 --set-runs-on
runyard status --host node-alpha
runyard doctor --host node-alpha
runyard remove --host node-alpha example/paper-2026
```

Here `gh` on your machine asks GitHub for the registration (or removal) token. The token is sent over SSH into a new private file in `/dev/shm` on the host, and the program on the host reads and deletes it. It never appears on a command line, and nothing stays on the host. If `gh` cannot get a token (for example without admin rights on the repository), the host asks for it instead. `--set-runs-on` also sets the repository variable `CI_RUNS_ON` with `gh`. `remove` finds the repository from the host's record (pass `--repo` if there is none). `--host` needs the program installed on the host, and `ssh <host>` working without extra options.

## Scratch sessions

Running a tool directly as the admin user leaves its caches in the home directory (a single Julia session can leave a gigabyte in `~/.julia`). `runyard scratch` prevents that: everything the session writes under `HOME` or the cache variables goes into `/var/tmp/runyard-scratch.<random>`, which is deleted when the shell or command exits, also after Ctrl-C. If a session is killed outright, its directory is removed by the next `scratch` session of the same user, and `doctor` reports it meanwhile. An existing juliaup installation (`~/.julia/juliaup`) stays usable through `JULIAUP_DEPOT_PATH`. `doctor` warns about tool caches (`~/.julia`, `~/.cargo`, `~/.cache`, and so on) in the homes of users in the `sudo` group.

Not covered: tools that ignore `HOME` and these variables (Java's `user.home` comes from the passwd database, so Maven's `~/.m2` is not redirected), and anything written outside the home directory.

## Installing

On your machine: the release binary with `install.sh` (README section 5), then `runyard update` keeps it at the latest release. A development build needs Rust and a clone at `~/runyard`: `cargo install --locked --path ~/runyard`, then `runyard update --dev`. runyard is not published on crates.io. On macOS only `--host`, `sync` and `update` are available; every other use acts on a Linux runner host and says so.

On the host, `host/install-cli.sh` (run by `init` and `update`) puts the program into `/opt/runyard/build/`: a release's program delivered by your machine (`--prebuilt`, checked against `SHA256SUMS`, the checkout's tag and its commit), or, for a development build only, one built from the host's checkout (when the source changed). A checkout at a release is never built. The bootstrap stages the program as a release directory and, with the runners drained, makes it `/usr/local/bin/runyard` together with the hooks.

**From 0.7 (`runyard`).** Run `runyard update` once in your old checkout after pulling 0.8.0: it installs `runyard` (and keeps `runyard` as the same program). Then `runyard update --host <host>` for each host, or `runyard update --all`. The hosts keep their paths, units and runner users; the runner units gain the seat gate.

## Status of verification

0.18 (the job apart from its runner): `cargo xtask systemd-test` checks that the runner unit delegates its cgroup with `OOMPolicy=continue`, that the allocator moves a stand-in Runner.Worker and its child into `job` while the listener stays in `listener`, and that `host stop-job` ends all of the job while the listener stays online without a restart (41 checks). The container has no memory controller: the kernel killing the whole job and not the listener when the unit runs out of memory, and the listener's protection, are reported as not verified there and are to be checked on a real host.

0.18 (what doctor looks for): `cargo xtask systemd-test` starts a process as a runner user outside the runners' units and an undeclared service: `doctor` fails and names both; once the process is stopped and the service declared (`expected-services`), neither is reported (40 checks). The classification is covered by unit tests and proptest invariants (a service the list does not name is never expected; a runner user's process outside its unit always fails), the trend by unit tests. Not covered: a whole real host's list (a stock Ubuntu Server 26.04 may run a service the list lacks; doctor then names it), `apt-check` on a real host, and the hourly records over days.

0.18 (keepalive and admission): `cargo xtask systemd-test` checks that a read token GitHub says expires within 14 days is reported by `status` and `doctor`, and that the note goes when a token without expiry is set (39 checks). The keepalive, the disk admission and the restart of the allocator by `runyard-recover.timer` are covered against stand-ins (`tests/seats.rs`, `tests/drain.rs`) and, for the keepalive, by unit tests and a proptest invariant (it never takes a busy runner's seat or one a queued job needs). Not covered: GitHub's real header, and a runner actually offline for days.

0.18: `cargo xtask systemd-test` checks that the network check writes the access lists to every runner unit and, where the kernel does not enforce them, fails with what got through while no runner takes a seat; that a job sees no process of another user; and the direct start and version follow of the runners (38 checks). The container used in development runs on a host with the hybrid cgroup layout, which does not apply systemd's IP access lists, so that the refusal of the LAN, the internet staying reachable and an exception opening its address are reported there as not verified; they are checked on a real host (pure cgroup v2).

0.12: `cargo xtask systemd-test` adds a runner of an organization: it starts from the template, the jobs queued in the repositories of its runner group count for its seat, a group open to other or public repositories makes `status` red and `doctor` fail, and the job-started hook refuses a job of a public repository as the runner's user (25 checks in all). The runner group's planning and changes by `sync` are covered by unit tests against a stand-in of GitHub. Not covered: GitHub's real runner-group API, and registering a real runner into the group (`config.sh --runnergroup runyard`).

0.11: `cargo xtask systemd-test` adds a private repository of the token's owner with queued jobs and no runner on the host: `status` names it under "repositories without runners", `doctor` warns and says to run `runyard sync`, seats do not move, and the note goes away when its jobs no longer wait (22 checks in all). Finding repositories by `serve = ["<owner>"]` (workflows and `CI_RUNS_ON`) and the hook's refusal of public repositories are covered by unit and shell tests against stand-ins of GitHub. Not covered: GitHub's real answers to `/user/repos` and to the contents API for a fine-grained token.

0.10: `cargo xtask systemd-test` adds a runner of the template: `start` installs the unit of a registered runner (a stand-in registration), which then waits for a seat, runs as its own `ry-` user in its repository's slice, is shown as `owner/repo #n`, runs the job hooks, and is removed with its user, files, drop-ins and slice (20 checks in all). The registration on GitHub under the new names and the migration by `sync` on a real host are not covered.

0.9: `cargo xtask systemd-test` runs the program against the real systemd 259 of Ubuntu 26.04 in a Docker container (systemd as PID 1) with stand-in runner units and a stand-in GitHub API: the seat gate, the runners' slices, seats moving to queued jobs and staying without them, a runner with a job keeping its seat, the fallback to turns with a rejected or missing token, and `status` and `doctor` on all of these. Not covered by it: GitHub's real API (its answers are modelled on the documented REST API), the real runner (`Runner.Listener`) and GitHub's routing of jobs.

0.8.0, checked in a Linux container (not a host): `cargo fmt --check`, `cargo clippy -D warnings` (Linux and `aarch64-apple-darwin`), the unit tests and the end-to-end tests of the command against a fake root (`tests/cli.rs`), and the shell tests in `tests/`, which run the built program against fake `systemctl` (including `freeze`/`thaw` and unit states), `journalctl`, `systemd-run` (which expands `$` like systemd), `apt-get`, `ssh` and `gh`, with real signals and real `flock` locks.

Not verified on a real host: everything that depends on the real systemd and kernel (the cgroup freezer, the transient units, the seat gate in `ExecStartPre`, the balancer, the timers), a real `apt-get full-upgrade` and reboot, and GitHub's routing of jobs to runners that come online in turn.
