# Design

Why runyard works the way it does. The code is the reference; this page gives the reasons the code does not.

## Principles

- **Workflows are free; the host refuses.** A workflow written for GitHub-hosted runners runs unchanged; only `runs-on` comes from the variable `CI_RUNS_ON`. What the host does not allow, it refuses itself, at the point where the rule applies, and says why.
- **Users stay free; safety is runyard's.** Nobody is asked to make a decision or a routine step for safety's sake. Limits are enforced by the host, not requested of a workflow.
- **The host does not go down.** A host runs every job of its repositories, so protecting the host comes before using it fully. Jobs never wait in a hook: a job that reaches a runner runs or is refused at once.
- **Private repositories only.** A public repository lets anyone run code through a pull request. Fork pull requests never reach these runners: the repository setting, the `runs-on` expression and the job-started hook each refuse them. A repository made public later loses its seats (runyard-scout asks GitHub), and the job-started hook refuses its jobs, and any job whose event does not say.
- **No site in the package.** Host names, addresses, repositories, labels and limits live in the operator's private configuration repository (`runyard.toml`, [sync.md](sync.md)). `cargo xtask check-public` (Gitleaks, a denylist kept outside the package, clippy) enforces it.
- **Rust, strictly.** No panics outside tests (`#![deny]` in `src/lib.rs`), unknown settings refused, values parsed once into types. Shell only where Rust cannot run yet.

## Decisions

**Like `ubuntu-latest`, not a copy of it.** The hosts run the Ubuntu release behind `ubuntu-latest` with the tools the main actions expect. Toolchains come from `setup-*` actions, as on GitHub; the hosted image is not reproduced and Nix is not used.

**Persistent runners, clean jobs.** Ephemeral runners would need a credential that can register runners on every host. Instead the job hooks empty the home directory, the tool cache, the work area and the runner user's temporary files at the start and the end of every job. Caches come from the workflow (`actions/cache`). The hooks run as the job's user, so they are not a trust boundary: they keep well-meaning jobs from leaving state behind. There is no sudo.

**Seats.** A host takes at most `max-concurrent-jobs` jobs at once. GitHub gives a job to any idle runner, so only that many runners are online; the others are on standby with their units stopped. runyard-master moves seats to the repositories whose jobs are queued or, without that, by turns. runyard-scout asks GitHub (with a read token per owner); runyard-master holds no token and acts on scout's answers only while they are fresh (a type that only a fresh answer can make), so a scout that stops leaves the seats by turns, never more seats. Scout is the one role that talks to the internet with a token, so it holds nothing else: it runs as a user systemd makes for it (DynamicUser), gets the tokens as credentials, writes only /run/runyard-scout and has no capabilities. The network check needs root (it writes the runners' lists and starts test units), so it is a timer of its own, runyard-netcheck. runyard-observe looks at the runners' jobs, memory, CPU and disk every 2 s and keeps what each job used; runyard-master gives a seat only on a look at most 10 s old, so an observe that stops gives no new seat while the running jobs go on. A runner on standby for 7 days gets a seat for a while, since GitHub removes a runner after 14 days offline.

**What a job gets.** Each job keeps a share of the memory budget and may use more while others do not need it; runyard-master slows and, as a last step, stops the job furthest over its share. CPU and disk I/O are shared by weight, and new seats wait while CPU pressure stays high. The host keeps memory for itself outside the jobs' budget. Thread defaults follow the share. Jobs reach the internet but not the LAN (systemd IP lists, checked by a test unit before any runner goes online; fail closed). With `job-network = isolated` (experimental) each runner also has a network namespace of its own behind NAT, so its localhost is its own (src/host/netns.rs). The job runs in its own cgroup apart from the runner's listener.

**The runners' version.** Runners are registered with `--disableupdate` and started with `--once`, one job per start. runyard installs new actions/runner versions itself, one runner first as a canary.

**Distribution and updates.** Releases and development builds are built by CI and installed only after the SHA-256, the build provenance (signed by `release.yml` from the release's tag, or by `dev.yml` from `main` at the build's commit, on a runner GitHub hosts) and `--version` check out; no host builds runyard. `runyard sync` installs on each host the build the declaration names (`channel`, or a pinned `version`); between syncs a host follows its channel in its maintenance window. `runyard update` changes only the workstation: one way to change a host. The new version first decides whether it can take the host over (`host check-upgrade`); a copy of the version in use runs the switch (`runyard-update`) and rolls back a version that does not work. Updates drain runners and never cut a job. Each release carries a manifest of what it places on the host (units, files, the names it keeps in runyard's directories): a switch removes what the release before placed and the new one does not, a rollback puts back the units of the release it returns to, and state goes when the last release kept for a rollback that used it is pruned. Settings and tokens are never removed, and what no release placed is reported by `doctor`, never removed.

**Tokens.** Registration and admin tokens stay on the workstation, in `gh`, and never appear on a command line. A host holds only a read token per owner (Actions: read).

**doctor expects leaks nobody thought of.** It sorts what it sees against an allowlist and reports everything else as unknown, with no setting to silence a finding.

**Several hosts.** No host is in charge. Each host reads the same declaration and GitHub's state; a host that is down is reported, not waited for.

## Code

- `src/cli/`: the commands run on the workstation (`sync`, `status`, `doctor`, `update`, ...).
- `src/host/master/`: runyard-master and the seats.
- `src/host/scout.rs`: runyard-scout (GitHub). `src/host/master/network.rs`: what jobs may reach, checked by runyard-netcheck.
- `src/host/update/`: follow, check-upgrade, runyard-update, bootstrap, OS maintenance.
- `src/host/clerk/`: the job hooks.
- `src/host/runner/`: runner instances, units and slices.
- `src/host/observe/`: runyard-observe (the look for runyard-master, each job's size and series) and the inventory.
- `src/` (top level): what both sides use (builds, the report, settings, names, ssh and gh).
- `host/`: what is installed on a host, not code: systemd units and settings (built into the program) and the shell entry points that run before the program exists. A host's runyard runs `host/install-cli.sh` from the checkout of the build it installs, so these paths stay where they are.
- `scheduler/` (crate `runyard-scheduler`): the decisions as pure functions, with property tests and a simulator ([testing.md](testing.md)).

## Not verified on a real host

Among others: memory pressure that ends in the kernel's OOM kill, a reboot after OS maintenance, a self-update that rolls back, and GitHub's routing of jobs between several hosts. The host side is tested against the real systemd of Ubuntu in a container (`cargo xtask systemd-test`), which is not a host.
