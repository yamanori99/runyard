# Development

runyard is a Rust workspace; `cargo test` drives the built program against stand-ins of `systemctl`, `gh` and the like ([Testing](#testing)). It builds on Linux and macOS. On Windows, work in WSL2: the program uses Unix-only APIs, and the hosts it manages are Linux.

```sh
cargo fmt --check && cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace     # also drives the built program against stand-ins (testkit)
shellcheck -x host/*.sh install.sh
actionlint .github/workflows/*.yml templates/workflows/*.yml
cargo xtask check-public --worktree # secrets and site-specific values (Gitleaks)
cargo xtask systemd-test            # the real systemd 259 in a container (needs Docker)
```

## Layout

- `src/cli/`: the commands run on the workstation (`sync`, `status`, `doctor`, `update`, ...).
- `src/host/master/`: runyard-master and the seats.
- `src/host/scout.rs`: runyard-scout (GitHub). `src/host/master/network.rs`: what jobs may reach, checked by runyard-probe.
- `src/host/update/`: the channel, check-upgrade, runyard-update, bootstrap, OS maintenance.
- `src/host/clerk/`: the job hooks.
- `src/host/runner/`: runner instances, units and slices.
- `src/host/observe/`: runyard-observe (the look for runyard-master, each job's size and series) and the inventory.
- `src/` (top level): what both sides use (builds, the report, settings, names, ssh and gh).
- `host/`: what is installed on a host, not code: systemd units and settings (built into the program) and the shell entry points that run before the program exists. A host's runyard runs `host/install-cli.sh` from the checkout of the build it installs, so these paths stay where they are.
- `scheduler/` (crate `runyard-scheduler`): the decisions as pure functions, with property tests and a simulator.
- `src/host/netns.rs`: the runners' own networks (`job-network = isolated`). `src/host/runner/reset.rs`: root's reset of a runner before each start.
- `tests/`, `testkit/`: tests that drive the built program against stand-ins. `xtask/`: `cargo xtask` (check-public, systemd-test, skew-test, netns-test, sim).
- `templates/workflows/`: workflow examples.

## Testing

From fast to slow, and a simulator. Nothing here needs a GitHub account or a runner host.

1. **Unit tests** (`cargo test --lib`): parsing, decisions (which runner gives its seat, the colours of `status`), the GitHub answers. The scheduler's decisions are pure functions in the `runyard-scheduler` crate (`scheduler/`); besides cases, `scheduler/tests/properties.rs` checks invariants over arbitrary hosts with proptest: only an idle runner ever gives its seat up (a job is never cut), a seat moves only for a reason (a lowered limit, turns, or queued jobs of another repository), nothing moves when nothing is queued, the ranking is an order of exactly the waiters, and the same host gives the same decision. It also runs whole simulated runs over arbitrary workloads (below) and checks that none breaks an invariant.
2. **The program against stand-ins** (`cargo test --test <name>`, files in `tests/`): the built program runs against a directory that stands in for `/` and stand-ins for `systemctl`, `journalctl`, `pgrep`, `systemd-run`, `apt-get`, `curl` and `gh` (one program, `runyard-fake`, in the `testkit` crate; src/bin/runyard-fake.rs documents each), with real signals and real `flock` locks. `cli.rs`: the commands on your machine (`status`, `doctor`, `add`, `remove`, `sync`; `add` only as sync and `--reregister` run it); `drain.rs`, `interrupt.rs` (an update interrupted by signals, a closed terminal or `kill -9`), `run_update.rs` (the update unit and its view), `release.rs`, `release_update.rs` (`runyard update` on your workstation), `hooks.rs`, `seats.rs`, `os_update.rs`, `sync_host.rs`, `runner_unit.rs`, `install.rs`: the host side. `process_rules.rs` checks that ssh and gh are started only through `src/run.rs`, so that no command waits for an answer nobody can see.
3. **The real systemd** (`cargo xtask systemd-test`): Ubuntu 26.04 with systemd 259, as on the hosts, in a Docker container with systemd as PID 1 (`tests/systemd/Dockerfile`). Needs Docker with privileged containers; on a host with the hybrid cgroup layout it gives the container a directory of the unified hierarchy. Stand-in runner units (`sleep infinity` as their own users) take the place of GitHub's runner, and a stand-in GitHub API, served by the test itself, answers runyard-master.

What the real-systemd test covers: a release and its drop-ins, the seat gate (`ExecCondition`: runners beyond the limit on standby, their start skipped without a failure or restart, no process waiting), the runners' slices under `runyard.slice`, seats moving to queued jobs and staying without them, a runner with a job keeping its seat, the fallback to turns with a rejected or a missing token, `status` and `doctor` on each of these, that no runner is left frozen, private repositories of the token's owner with queued jobs and no runner here (`status` "repositories without runners", `doctor`, seats unmoved), a runner of an organization (seat by the queued jobs of its runner group, an open group as a fault, the hook refusing a public repository), and a runner of the template of 0.10 (`runyard-runner@owner.repo.n`): installed by `start`, its user, slice and seat, `status`, the job hooks, and `remove --purge`; a runner registered for runyard to keep its version (0.18): systemd runs `Runner.Listener` directly (no runsvc.sh, no node; SIGINT, no restart after 1, 5 or 7), `host runner-update` swaps a stand-in actions/runner checked against the digest of a stand-in release, tries it out, and goes back to the old files and marks the version bad when it does not stay up. The network check (0.18): the access lists in every runner unit, and the check trying them in a unit of its own, a job refused the LAN and reaching the internet and localhost, and an exception opening an address; where the kernel does not apply the lists, the test checks instead that the check fails, names what got through and keeps every runner off its seat, and prints the checks it could not make as `NOT VERIFIED HERE` (not counted as passed). A job seeing no process of another user. The job apart from the runner (0.18): runyard-master moves a stand-in Runner.Worker and its child out of the listener's subgroup, and `host stop-job` ends them while the listener stays. If this machine's network inspects TLS, the container trusts `SSL_CERT_FILE` too, so that runyard's check of the clock against GitHub works in it. `--keep` leaves the container for a look (`docker exec -it runyard-systemd-test bash`).

4. **Older hosts** (`cargo xtask skew-test`, in CI side by side with `--from release`, `--from oldest` and `--from dev`): the latest release, the oldest release a new version takes over, and the newest development build each set up a host in the same container with their own `runyard init --host`, and this commit's runyard syncs it to this commit's build; the host must run it with runyard-master up, and a second sync must find everything as declared. The host fetches its source from GitHub, so the commit must be pushed; it also needs network access to GitHub and a token for gh (`GH_TOKEN`).

5. **A runner's own network** (`cargo xtask netns-test`, in CI on a GitHub-hosted runner, as root): the network namespace of `job-network = isolated`, checked for name resolution, HTTPS through NAT, a large download, IPv6 that fails at once, a denied address that fails at once and is recorded, and a localhost of its own.

What no test here covers: GitHub's real API (the stand-in follows the documented REST API), the real runner (`Runner.Listener`), GitHub's routing of jobs to runners that come online, `apt-get` and a reboot. Those are checked on a real host; [design.md](design.md#not-verified-on-a-real-host) names what has not been.

### Coverage

CI counts both on every push to main and makes the README badge from the sum. A pull request counts both too when it changes what runs on a host (`src/host/`, `host/`, `scheduler/`, doctor, the settings, the build, or the test itself; the list is in `.github/workflows/coverage.yml`), and `cargo test` only otherwise: under coverage, the test's own files sit in the container as they would on a host, and doctor checks them as it checks a host. To count them here:

```sh
source <(cargo llvm-cov show-env --sh)
cargo llvm-cov clean --workspace
cargo test --workspace
cargo xtask systemd-test
cargo llvm-cov report --summary-only --ignore-filename-regex '(xtask|testkit)/'
```

Under `cargo llvm-cov`, `systemd-test` builds runyard with counters that live in their file as they change (so daemons killed with the container still count), has every process in the container write its profile, and copies the profiles back next to those of `cargo test`.

### The simulator

`scheduler/src/sim.rs` models one host in steps of one second: repositories push jobs, GitHub hands a queued job to an idle online runner of its repository, a runner takes some seconds from its seat to online, and runyard-master's decisions move the seats, with or without the demand (asked every `poll` seconds). Runs are deterministic for a seed. At every step it checks that no more runners hold seats than the limit and that no runner with a job is told to give its seat up; at the end, that every job ran.

`cargo xtask sim [RUNS]` compares the policies on the same workloads (three repositories with three runners each on three seats, about 60 % busy, 8 hours; 20 seeds by default): the mean, 90th percentile and longest wait of a job, the seats moved, and the seat hours spent offline or idle while a job was queued. It is a model: it leaves out GitHub's own delays, the listener's real sign-in and the jobs' use of the host.

