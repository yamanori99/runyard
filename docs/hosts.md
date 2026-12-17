# Hosts

What runs on a runner host, how its jobs share it, what they may reach, and how the host stays clean and up to date. The settings named here are declared in `runyard.toml` ([sync.md](sync.md)) and listed by `runyard config list` on a host.

## A host for runyard alone

runyard assumes that a host is given to it alone: you log in to look and to fix, but you do not run other work there. runyard keeps to its own (it stops and removes only its own units, users, files and processes), but it shares the host as its own, and what else runs is not taken into account:

- **Memory.** The jobs together may use the host's memory less the reserve described below; what else runs has the reserve, less 512 MiB that runyard's own services keep. Another program that needs more makes the kernel reclaim from everything, and when memory runs out, the kernel may end that program rather than a job.
- **Reboots.** OS maintenance waits for running jobs, not for people logged in or for programs of their own: when an update needs it, the host reboots in its window.
- **The host's settings.** Each update of runyard sets the time zone to UTC and the hardware clock to UTC, and gives the root file system the free space of its LVM volume group. Each day, the journal is cut to its last 30 days and apt's cache is cleared.
- **The network.** With `job-network = isolated`, the host forwards its runners' traffic; on a host that did not forward before, it forwards nothing else, apart from Docker's networks.

## What runs

Each repository gets a few runners on each host, each with its own Unix user. A host has `max-concurrent-jobs` seats, one for each job that may run at once: that many runners are online on GitHub, and the others are on standby, offline and with no process. `runyard-master` decides which runners hold the seats, giving them to the repositories whose jobs are waiting.

On a host with two seats and n runners of one repository, two of them online (one running a job, one waiting for one), this is what runs. There is one `Runner.Listener` for each runner that holds a seat, so at most as many as the host has seats (`max-concurrent-jobs`). Lines drawn with `┊` are not processes: a runner on standby has none, so a process viewer (`ps -ef --forest`, `top`, `systemd-cgls`) does not show it; `runyard status` does.

```
systemd
├─ runyard-master                      resident (runyard-master.service): gives the seats,
│  │                                   shares memory; holds no token
│  ┊ standby: owner.repo.3 … .n        not processes: runners offline on GitHub, waiting for
│  ┊                                   a seat; runyard-master starts one when a seat frees
├─ runyard-scout                       resident (runyard-scout.service), as a user of its own:
│                                      asks GitHub which jobs wait
├─ runyard-observe                     resident (runyard-observe.service): looks at the jobs,
│                                      memory, CPU and disk; keeps what each job used
├─ runyard-probe                       for a moment when due (runyard-probe.timer): checks
│                                      that jobs cannot reach the LAN
├─ runyard-wreck                       every 2 minutes, for a moment (runyard-wreck.timer): starts
│                                      what an interrupted update or a crash left stopped
├─ Runner.Listener                     one per runner holding a seat, resident while it holds it
│  │                                   (runyard-runner@owner.repo.1.service)
│  └─ Runner.Worker                    one job, from its start to its end
│     ├─ runyard-clerk job-started     for a moment: refuses what may not run, cleans
│     ├─ bash, julia, cargo, ...       the steps of the job
│     └─ runyard-clerk job-completed   for a moment: cleans
└─ Runner.Listener                     the second seat's runner, online and waiting for a job
                                       (runyard-runner@owner.repo.2.service)
```

`runyard-master`, `runyard-scout`, `runyard-observe`, `runyard-probe`, `runyard-wreck` and `runyard-clerk` are the one `runyard` program under the names of their roles. Timers also start, for a moment, the OS maintenance (`runyard-os-update`, checked every 15 minutes), the check for a new actions/runner (`runyard-runner-update`, hourly), the clock check (`runyard-clock`, at boot and hourly) and a daily cleanup (`runyard-cleanup`); with `job-network = isolated`, each runner's network is set up by `runyard-netns@`.

## Seats and resources

The host decides what each job may use; a workflow asks for nothing and cannot take more. The drawing shows a host with four seats: two runners are running jobs, two are online and waiting for one.

<p align="center"><a href="images/sharing.svg"><img src="images/sharing.svg" width="100%" alt="Seats held by runners of three repositories, memory shares with one job borrowing from the share of a runner without a job, CPU and disk I/O shared by weight, and the free disk space a host keeps"></a></p>

- **Seats.** At most `max-concurrent-jobs` jobs run at once. Each repository has one runner per seat, and only a runner holding a seat is online on GitHub; the others are on standby, with no process. `runyard-master` gives a free seat to a repository whose jobs are waiting (with a read-only token; without one, the runners take turns). A runner with a job keeps its seat until the job ends. An idle runner of a repository with nothing queued gives its seat to a repository with jobs queued, also while memory holds the free seats back.
- **Memory.** The host keeps a reserve for the OS, the runners' listeners and runyard, and divides the rest into one share per seat. `runyard-master` keeps to four rules:
  1. *Admission.* A runner goes online only if what the running jobs are known to need (from their past runs) and what the queued job it may take is known to need (a share at least) fit, and enough memory is free.
  2. *Borrowing.* A job may grow into what the others neither use nor hold as their shares; a runner without a job holds only what it uses.
  3. *Giving back.* When another job needs its share, a job beyond its share is slowed until it is back within it. It is not stopped.
  4. *Stopping.* Only if memory is nearly used up and a job within its share keeps waiting for it, the job furthest beyond its share is stopped, with the reason in its log. A job within its share is never stopped.
- **CPU and disk I/O** are shared by equal weight, with no cap: a job alone may use the whole host. While two or more jobs keep waiting for CPU, no further job is started until they wait less. Tools that start one thread per CPU (Julia, OpenBLAS, Rayon, ...) get a default of the job's part of the CPUs; a value set in the workflow wins.
- **Disk space.** Below `min-free-gib` free, no runner goes online, and a job that gets through is refused with the reason. What a job wrote is removed after it.

What a runner costs in each state of the figure:

| State | GitHub minutes | Job time | On the host |
|---|---|---|---|
| running a job | none: GitHub does not bill self-hosted runners (its billing documentation, checked December 2026) | the job's `timeout-minutes` runs from when the runner takes the job; GitHub's limit for a self-hosted job is 5 days | the job's processes, within its seat and its memory share |
| online, waiting for a job | none | none: no job is running | one `Runner.Listener` process waiting on GitHub; it holds a seat, and its memory share stays reserved for the job it may get, though running jobs may borrow it meanwhile |
| standby | none | none: a queued job waits on GitHub, where nothing counts against its timeout (GitHub cancels a job that waits more than 24 hours) | nothing: its service is stopped |

GitHub announced a per-minute charge for self-hosted runners in private repositories for 2026 and then postponed it; see [its billing documentation](https://docs.github.com/en/billing/concepts/product-billing/github-actions) for the current terms.


## Network

Jobs reach the internet, not the LAN. The runner units carry systemd's IP access lists: private and shared (CGNAT) ranges, link-local, multicast and broadcast, and the host's own subnets are denied, and so are the ranges in `deny-networks` (for example a site's own network beyond its router; `doctor` names the first public address past the router that jobs reach, and `sync` suggests the line to declare; to find who holds that address, `sync` on your workstation (never a host) asks rdap.org, which passes the address to the registry, and keeps the answer for 30 days in `~/.cache/runyard/rdap`). `allow-networks` opens a range on the LAN, each with its reason. Jobs see neither the system bus nor Avahi's socket.

`runyard-probe` (as root, after boot and then every 10 minutes; its timer looks each minute whether a check is due) writes the lists and tries them in a unit of its own; until a check has passed since boot, no runner goes online. A list that does not hold keeps every runner offline (fail closed).

`job-network` decides where a job's localhost is:

- `shared` (the default): jobs use the host's network stack, within the lists above; `127.0.0.1` is the host's.
- `isolated` (experimental): each runner has a network namespace of its own, out to the internet through NAT only. A job's `127.0.0.1` is its own, so services it starts are reachable and the host's are not; names resolve through the host's resolver; a connection to a denied range fails at once, and the job's log names it.

## Between jobs

Every job starts on a clean runner. A runner takes one job per start (`--once`), and before each start root puts it back: its home keeps only the runner and an emptied work area, the shell files come again from `/etc/skel`, and processes of its user outside the runner's unit are killed; the runner's journal names what was removed. The job hooks (`runyard-clerk`) also clean at the start and the end of each job, as the job's user. A runner that cannot be put back does not start.

A job that `runyard-clerk` refuses (a public repository, a pull request from a fork, a full disk) ends at once with the reason in its log; no job waits in a hook.

## Jobs that need a re-run

Two kinds of job end without having run to their end, and `runyard status` names each for a day, so that someone re-runs it on GitHub:

- **Cut off by a stop.** A runner's service stopped while it ran a job (the host's record keeps these lines for 30 days). Updates and maintenance wait for running jobs, so this is rare.
- **Not acquired.** GitHub cancelled the job as "not acquired by Runner of type self-hosted even after multiple attempts". A runner takes one job per start, and when many jobs are queued at once, GitHub may keep offering a job to a runner that has already taken another, until it gives up. runyard cannot see this happen, only the result: `runyard-scout` looks up each queued job that leaves the queue, and takes one that ended cancelled with no runner, in a run that failed with no failed job, for such a job. `doctor` names these jobs too.

## Updates and maintenance

- **runyard itself.** Each host follows its `channel` (`release`, the default; `dev`; or `off`) and installs a new build in its maintenance window, after the same checks as `runyard update` (SHA-256, build provenance, `--version`), with its runners drained; a build that does not work is taken back. A pinned `version` in the declaration holds it. `runyard sync` brings a host to the declared build at once.
- **A host that may be out of date takes no job.** It needs, within `stale-after-hours` (48 by default; at least the days between its maintenance windows and one more), a look of its channel that found it up to date, or the switch to the build it runs. It takes no job either when the newest look found that it cannot take the newest release by itself, or when it runs a runyard older than the minor before the latest release. `doctor` says which, and `runyard sync` brings it back. With `channel = "off"`, whoever runs `sync` keeps it current.
- **actions/runner.** Runners are registered with `--disableupdate`; runyard installs new versions itself, one runner first, after checking the download.
- **The OS.** Each host runs `apt full-upgrade` once a night in its window (`os-update-window`, `os-update-days`), with its runners drained, and reboots only when an update needs it. Hosts with the same window start at different minutes (`os-update-offset`).
- **No cut jobs.** Updates and OS maintenance wait until running jobs end, and run to their end on the host even if your terminal closes. While a host is down, its jobs wait on GitHub.
