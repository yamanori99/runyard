# Hosts

What runs on a runner host, how its jobs share it, what they may reach, and how the host stays clean and up to date. The settings named here are declared in `runyard.toml` ([sync.md](sync.md)) and listed by `runyard config list` on a host.

## A host for runyard alone

runyard assumes that a host is given to it alone. You log in to look and to fix, but you do not run other work there.

runyard stops and removes only its own units, users, files and processes. But it uses the host as its own, and it does not take into account what else runs:

- **Memory.** The jobs together may use the host's memory less the reserve described [below](#seats-and-resources). What else runs has the reserve, less 512 MiB that runyard's own services keep. Another program that needs more makes the kernel reclaim memory from everything. When memory runs out, the kernel may end that program rather than a job.
- **Reboots.** OS maintenance waits for running jobs. It does not wait for people who are logged in, or for programs of their own. When an update needs a reboot, the host reboots in its window.
- **The host's settings.** Each update of runyard sets the time zone and the hardware clock to UTC, and gives the root file system the free space of its LVM volume group. Each day, apt's cache is cleared. The journal is left to journald's own limits.
- **The network.** With `job-network = isolated` (the default), the host forwards its runners' traffic. On a host that did not forward before, it forwards nothing else, apart from Docker's networks.

## Setting up a host

`runyard init --host <host>` prepares a machine, from your workstation. The steps around it are in the README's [Getting started](../README.md#getting-started). This section says what each step expects.

**Before `init`:**

- Install Ubuntu Server 26.04 from the installer, with a host name of its own and a user that may use `sudo`. Do not copy one host's disk to another: `sync` stops when two hosts have the same machine name or the same `/etc/machine-id`.
- Make `ssh <host>` reach the machine by the name you will write in the declaration, for example with an entry in `~/.ssh/config`. Use the machine's own host name: its runners are named `<machine name>-<n>` on GitHub, and `sync` warns when the two names differ.
- Decide which builds the host is to run. `init` installs the build your workstation runs, and a host never goes to an older build by itself. So a workstation on a development build gives the host a development build, and the host keeps it until a newer release comes out, unless its `version` in the declaration says otherwise.

**What `init` does:**

1. It sets up key login. If key login does not work yet, it runs `ssh-copy-id`, which asks for the password once.
2. It installs runyard, the apt packages that the main actions expect (`host/packages.txt`) and the GitHub CLI.
3. It changes these settings of the host: the time zone and the hardware clock go to UTC, and the root file system takes the free space of its LVM volume group.
4. It runs `doctor`.

`doctor` ends with several warnings on a new host: it has no runners and no read token yet, among other things. Read them once. A failure is something to fix before going on, and a warning that is still there after the first `sync` deserves a look.

**After `init`:**

1. Give the host its read token: `runyard token set <owner> --host <host>` ([sync.md](sync.md#read-tokens)). Each host needs its own copy. Without one, the host's seats go by turns, and it installs no new runyard by itself.
2. Add the host to the declaration, then run `runyard sync`. Add it only after `init` has ended: a declared host without runyard stops `sync` for every host, with nothing changed.
3. Check it: `runyard doctor --host <host>`.

Settings that every host of your site needs belong in `[defaults]` of the declaration, not in one host's table. A new host gets only `[defaults]` and what its own table says ([sync.md](sync.md#settings)).

## What runs

Each repository gets one runner per seat on each host that serves it, and each runner has its own Unix user. A host has `max-concurrent-jobs` seats, one for each job that may run at once. That many runners are online on GitHub. The others are on standby: offline, and with no process. `runyard-master` decides which runners hold the seats, and gives them to the repositories whose jobs are waiting.

The drawing below shows a host with two seats and n runners of one repository. Two runners are online: one runs a job, one waits for one. There is one `Runner.Listener` for each runner that holds a seat, so at most as many as the host has seats.

Lines drawn with `┊` are not processes. A runner on standby has none, so a process viewer (`ps -ef --forest`, `top`, `systemd-cgls`) does not show it. `runyard status` does.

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

`runyard-master`, `runyard-scout`, `runyard-observe`, `runyard-probe`, `runyard-wreck` and `runyard-clerk` are the one `runyard` program under the names of their roles.

Timers also start these units, each for a moment:

| Unit | When | What |
|---|---|---|
| `runyard-os-update` | every 15 minutes | starts the OS maintenance when it is due |
| `runyard-runner-update` | hourly | looks for a new actions/runner |
| `runyard-clock` | at boot and hourly | checks the clock against GitHub's, and sets it when network time does not |
| `runyard-cleanup` | daily, at the host's start in its maintenance window | removes old runner logs and apt's cache |

With `job-network = isolated`, each runner's network is set up by `runyard-netns@`.

Ubuntu takes network time from NTS servers (TCP port 4460). On a network that blocks that port the clock is never synchronized, and `runyard-clock` keeps it right within seconds. `doctor` then says why, and gives the command that lets chrony use plain NTP servers. runyard does not run it: it gives up the authentication of the time.

## Seats and resources

The host decides what each job may use; a workflow asks for nothing and cannot take more. The drawing shows a host with four seats: two runners are running jobs, two are online and waiting for one.

<p align="center"><a href="images/sharing.svg"><img src="images/sharing.svg" width="100%" alt="Seats held by runners of three repositories, memory shares with one job borrowing from the share of a runner without a job, CPU and disk I/O shared by weight, and the free disk space a host keeps"></a></p>

- **Seats.** At most `max-concurrent-jobs` jobs run at once. Left at `auto`, the number follows the host's memory and CPUs.
  - Each repository has one runner per seat. Only a runner that holds a seat is online on GitHub. The others are on standby, with no process.
  - `runyard-master` gives a free seat to a repository whose jobs are waiting. This needs the host's read-only token. Without one, the runners take turns.
  - A runner with a job keeps its seat until the job ends.
  - An idle runner of a repository with nothing queued gives its seat to a repository with jobs queued. It also does so while memory holds the free seats back.
- **Memory.** The host keeps a reserve for the OS, the runners' listeners and runyard, and divides the rest into one share per seat (`memory-per-job`). `runyard-master` keeps to four rules:
  1. *Admission.* A runner goes online only if two amounts fit together and enough memory is free. The first is what the running jobs are known to need, from their past runs. The second is what the queued job it may take is known to need, which is a share at least.
  2. *Borrowing.* A job may grow into what the others neither use nor hold as their shares. A runner without a job holds only what it uses.
  3. *Giving back.* When another job needs its share, a job beyond its share is slowed until it is back within it. It is not stopped.
  4. *Stopping.* A job is stopped only if memory is nearly used up and a job within its share keeps waiting for memory. Then the job furthest beyond its share is stopped, with the reason in its log. A job within its share is never stopped.

  The reserve, the swap a job may use, how a job's size is expected from its past runs and when a job counts as waiting are settings of the host, each with a default and a range ([sync.md](sync.md#the-values-of-a-hosts-decisions)).
- **CPU and disk I/O** are shared by equal weight, with no cap. A job alone may use the whole host. While two or more jobs keep waiting for CPU, no further job is started until they wait less (the settings `cpu-gate-*`). Tools that start one thread per CPU (Julia, OpenBLAS, Rayon, ...) get a default of the job's part of the CPUs. A value set in the workflow wins.
- **Disk space.** Below `min-free-gib` free (`auto`: a tenth of the disk), no runner goes online, and a job that gets through is refused with the reason. What a job wrote is removed after it.

What a runner costs in each state of the figure:

| State | GitHub minutes | Job time | On the host |
|---|---|---|---|
| running a job | none | the job's `timeout-minutes` runs from when the runner takes the job | the job's processes, within its seat and its memory share |
| online, waiting for a job | none | none: no job is running | one `Runner.Listener` process that waits on GitHub. It holds a seat. Its memory share stays reserved for the job it may get, though running jobs may borrow it meanwhile. |
| standby | none | none: a queued job waits on GitHub, where nothing counts against its timeout | nothing: its service is stopped |

These are GitHub's terms, not runyard's, as its documentation said in December 2026:

- GitHub does not bill self-hosted runners by the minute. It announced a per-minute charge for self-hosted runners in private repositories for 2026 and then postponed it. See [its billing documentation](https://docs.github.com/en/billing/concepts/product-billing/github-actions) for the current terms.
- A job on a self-hosted runner may run for 5 days at most.
- GitHub cancels a job that waits in the queue for more than 24 hours.

## Network

Jobs reach the internet, not the LAN. The runner units carry systemd's IP access lists.

Denied:

- private and shared (CGNAT) ranges, link-local, multicast and broadcast addresses;
- the host's own subnets;
- the ranges in `deny-networks`, for example a site's own network beyond its router.

Allowed besides the internet:

- the ranges in `allow-networks`, which opens ranges on the LAN, each with its reason.

Jobs see neither the system bus nor Avahi's socket.

**Finding what to deny.** `doctor` names the first public address past the router that jobs reach, and `sync` suggests the line to declare. To find who holds that address, `sync` asks rdap.org, which passes the address to the registry. It asks from your workstation, never from a host, and keeps the answer for 30 days in `~/.cache/runyard/rdap`. `sync --no-rdap` sends nothing ([sync.md](sync.md#it-may-ask-rdaporg-about-an-address)).

**Checking the lists.** `runyard-probe` writes the lists and tries them in a unit of its own. It runs as root, after boot and then every 10 minutes; its timer looks each minute whether a check is due. Until a check has passed since boot, no runner goes online. A list that does not hold keeps every runner offline (fail closed).

`job-network` decides where a job's localhost is:

- `isolated` (the default): each runner has a network namespace of its own, out to the internet through NAT only.
  - A job's `127.0.0.1` is its own, so services it starts are reachable and the host's are not.
  - Names resolve through the host's resolver.
  - A connection to a denied range fails at once, and the job's log names it.
  - The runners' addresses are in the `/24` of their gateway, `10.237.0.1`. On a host that uses or reaches that range, or whose firewall drops forwarded traffic, no runner goes online, and `doctor` says why.
- `shared`: jobs use the host's network stack, within the lists above. `127.0.0.1` is the host's.

## Between jobs

Every job starts on a clean runner. A runner takes one job per start (`--once`). Before each start, root puts the runner back:

- Its home keeps only the runner and an emptied work area.
- The shell files come again from `/etc/skel`.
- Processes of its user outside the runner's unit are killed.

The runner's journal names what was removed. A runner that cannot be put back does not start. The job hooks (`runyard-clerk`) also clean at the start and the end of each job, as the job's user.

`runyard-clerk` refuses a job in these cases:

- its repository is public;
- it comes from a fork, or its event does not say where it comes from;
- the host has less free disk space than `min-free-gib`;
- its runner holds no seat.

A refused job ends at once with the reason in its log. No job waits in a hook.

## Jobs that need a re-run

Two kinds of job end without having run to their end. `runyard status` names each for a day, so that someone re-runs it on GitHub.

- **Cut off by a stop.** A runner's service stopped while it ran a job. Updates and maintenance wait for running jobs, so this is rare. The host's record keeps these lines for 30 days.
- **Not acquired.** GitHub cancelled the job as "not acquired by Runner of type self-hosted even after multiple attempts". `doctor` names these jobs too.
  - *The likely cause* (not confirmed): a runner takes one job per start. When many jobs are queued at once, GitHub may keep offering a job to a runner that has already taken another, until it gives up.
  - *How runyard finds it.* runyard cannot see this happen, only the result. `runyard-scout` looks up each queued job that leaves the queue. It takes a job for "not acquired" when the job ended cancelled with no runner, in a run that failed with no failed job. This needs the host's read token.

While a queued job keeps waiting for 10 minutes although a runner of its repository is idle, `status` and `doctor` name it as well and ask for a re-run.

## Updates and maintenance

Each host has a maintenance window, once a day (`maintenance-window`, in UTC; `maintenance-days` limits it to some days). The default window is 18:00 to 21:00 UTC. Set it to the hours when your hosts are least used.

- **runyard itself.** A host follows its channel, `release` (the default) or `dev`.
  - It installs a new build in its maintenance window, with its runners drained. The checks are the same as for `runyard update`: SHA-256, build provenance, `--version`. A build that does not work is taken back.
  - A `version` in the declaration holds the host at that build. The host then follows no channel (`runyard config list` shows `channel` as `off`), and whoever runs `sync` keeps it current.
  - `runyard sync` brings a host to the declared build at once.
- **A host that may be out of date takes no job.** `doctor` says which of these cases applies, and `runyard sync` brings the host back:
  - Within `stale-after-hours`, the host has neither looked at its channel and found itself up to date, nor switched to the build it runs. The default is 48 hours. Set at least the days between its maintenance windows and one more.
  - Its newest look found that it cannot take the newest release by itself.
  - It runs a runyard older than the minor before the latest release.

  A host that follows no channel (a `version` in the declaration) is not checked.
- **actions/runner.** Runners are registered with `--disableupdate`. runyard installs new versions itself, one runner first, after checking the download.
- **The OS.** Each host runs `apt full-upgrade` once in each window, with its runners drained, and reboots only when an update needs it. Hosts with the same window start at different minutes (`maintenance-offset`). `os-update = off` turns this off.
- **No cut jobs.** Updates and OS maintenance wait until running jobs end. They run to their end on the host even if your terminal closes. While a host is down, its jobs wait on GitHub.
