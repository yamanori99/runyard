# The declaration and sync

`runyard sync` makes the hosts match a declaration file. The file is kept apart from runyard, normally in a private repository of your own. Everything that belongs to your site lives there, not in runyard: host names, repositories, limits and labels.

```sh
git clone <your private configuration repository> ~/.config/runyard
runyard sync                 # shows the plan, asks once (y/N), then changes the hosts
runyard sync --yes           # the same without asking (scripts)
runyard sync --host <host>   # this host of the declaration only
runyard sync --watch         # shows the sync running on the hosts (or how the last one ended)
runyard sync --cancel        # stops it (and an install of runyard) after the step it is in
```

`sync` looks for the file in this order:

1. `--file <path>`
2. `$RUNYARD_FILE`
3. `~/.config/runyard/runyard.toml` (`$XDG_CONFIG_HOME` is honoured)

`sync` is the command that makes hosts match the file. `runyard update` changes only your workstation.

## The declaration file

```toml
# settings for every host
[defaults]
config = { max-concurrent-jobs = 2, min-free-gib = 20 }
serve = ["example/paper-2026"]          # <owner>/<repo>, private; for the hosts without their own

# one table per host; the name is what `ssh <name>` reaches
[hosts.node-alpha]
config = { max-concurrent-jobs = 3 }    # wins over [defaults]
serve = ["example/paper-2026", "example/weather-model-dev"]

[hosts.node-beta]
channel = "dev"                         # runyard's builds: "release" (default) or "dev"

[hosts.node-gamma]
version = "0.22.1"                      # keep this one build; "dev@<commit>" names a development build

# settings of one repository, wherever it is served (optional)
[repos."example/weather-model-dev"]
labels = "gpu"                          # extra labels for these runners
runs-on = true                          # set CI_RUNS_ON on the repository (default true)
```

### Keys

| Key | Where | Meaning |
|---|---|---|
| `config` | `[defaults]`, `[hosts.<name>]` | The host's settings ([below](#host-settings)). A host's own value wins over `[defaults]`. |
| `serve` | `[defaults]`, `[hosts.<name>]` | What the host serves: `<owner>/<repo>`, or an owner alone ([below](#serving-a-whole-owner)). `[defaults]` is for the hosts without their own `serve`. |
| `channel` | `[defaults]`, `[hosts.<name>]` | Which builds of runyard the host runs: `"release"` (the default) or `"dev"`. |
| `version` | `[defaults]`, `[hosts.<name>]` | One build the host keeps: `"X.Y.Z"`, or `"dev@<commit>"` with the first 12 digits of the commit or more. It may be older than what the host runs, down to the oldest version this runyard takes over. |
| `labels` | `[repos."<owner>/<repo>"]` | Extra labels for the repository's runners. |
| `runs-on` | `[repos."<owner>/<repo>"]` | Whether `sync` sets `CI_RUNS_ON` on the repository (default `true`). |
| `exclude` | top of the file | Repositories that are never served, even when an owner's look finds them. |
| `status-timeout` | top of the file | How many seconds `runyard status --all` waits for a host's answer (1 to 600, default 20). |

`[repos."<owner>/<repo>"]` only sets the details of a repository that `serve` names or finds. Which hosts run it is said by `serve` alone. Settings of a repository that no host serves do nothing, and `sync` says so.

### Host settings

`config` takes the settings that `runyard config list` shows on a host:

`max-concurrent-jobs`, `min-free-gib`, `memory-per-job`, `allow-networks`, `deny-networks`, `job-network`, `expected-services`, `labels`, `stale-after-hours`, `os-update`, `maintenance-window`, `maintenance-days`, `maintenance-offset`, `github-share`, and the values of the host's decisions [below](#tuning-values).

`true` and `false` stand for on and off. `channel` is not one of them in the file: write `channel` or `version` in the host's table.

A host's `config` and that of `[defaults]` are put together key by key: the host's value wins for a key it names, and the other keys come from `[defaults]`. So a setting that every host needs, such as `deny-networks` for your site's network, belongs in `[defaults]`. Written in one host's table, it does not reach a host you add later.

Every key is checked when the file is read. An unknown key, a setting out of range or a repository listed twice is an error that names the line's table, and nothing is changed.

A setting that runyard no longer has also stops `sync`, which shows the lines to delete or to write instead.

**Nothing changes behavior unseen.** For each host, the plan lists every setting that differs from runyard's defaults, with where it comes from (`[defaults.config]` or `[hosts.<name>.config]`). `runyard status` and `doctor` list the same on the host. A setting the file does not declare is the default. So a value changed on the host by hand (`runyard config set`) is planned back to the default, with a note saying so. Declare it to keep it.

### Tuning values

How much a host keeps for itself, when it holds a job back and when it stops one are settings too. runyard works the defaults out from the host, or uses the value in the table. You can set any of them, for all hosts or for one. Each has a range, and `sync` refuses a value outside it and changes nothing. The lower ends are what keeps a host up, so no setting can take that away.

| Key | Default | Range | What it decides |
|---|---|---|---|
| `max-concurrent-jobs` | `auto` | `auto`, 0 to 16 | Jobs that run at once. `auto`: one for each 4 GiB of the jobs' memory, as many as the host has CPUs at most. 0: no limit. |
| `min-free-gib` | `auto` | `auto`, 1 to 10000 | Free disk space a job needs to start. `auto`: a tenth of the disk the runners work on, 10 to 50. |
| `memory-reserve` | `auto` | `auto`, `1G` or more | Memory the host keeps for the OS, the runners' listeners and runyard. The rest is the jobs'. `auto`: an eighth of the host's memory, `1G` to `4G`. |
| `swap-per-job` | `auto` | `auto`, `0M` or more | Swap a job may use. `auto`: a quarter of its memory. |
| `tasks-per-job` | 4096 | 512 to 65536 | Processes and threads of a runner and its job together. |
| `job-size-runs` | 5 | 1 to 50 | How many of a job's last runs its memory is expected from. |
| `job-size-margin` | 15 | 0 to 100 | Percent added while a job has fewer runs than that. |
| `job-size-prior` | 50 | 10 to 100 | Percent of the jobs' memory counted for a job when nothing is known of it or of its repository. |
| `memory-stop-pressure` | 10 | 5 to 50 | Percent of the time a job's tasks all wait for memory from which the job counts as waiting. |
| `memory-stop-after-seconds` | 30 | 10 to 600 | How long a job within its memory must wait, with the jobs' memory used up, before the job furthest beyond its own is stopped. |
| `cpu-gate-close-percent`, `cpu-gate-close-seconds` | 40, 120 | 10 to 100, 30 to 900 | No further job starts once the jobs have waited for CPU this share of the time for this long. |
| `cpu-gate-open-percent`, `cpu-gate-open-seconds` | 20, 60 | 0 to 99, 10 to 900 | Jobs start again once the waiting has been below this for this long. |
| `cpu-gate-min-jobs` | 2 | 1 to 17 | The running jobs from which waiting for CPU holds a further job back. 17: never. |

```toml
[defaults]
config = { job-size-margin = 30 }

[hosts.big]
config = { memory-reserve = "8G", max-concurrent-jobs = 8 }
```

`runyard config list` on a host shows what each `auto` comes to there. Whatever is set, at least 512 MiB of the host's memory stays outside the runners' reach, and runyard's own services keep theirs.

### Serving a whole owner

```toml
exclude = ["example/scratch"]           # never served, even when found

[defaults]
serve = ["example"]                     # every host without its own serve

[hosts.node-alpha]
serve = ["example", "example/shared-tool"]   # an owner, or <owner>/<repo>
```

In `serve`, `<owner>/<repo>` is that repository. An owner alone is every private, unarchived repository of the owner that wants these runners.

At each `sync`, runyard looks through the owner's repositories with `gh` on your workstation. It takes a repository when its variable `CI_RUNS_ON` is set, or when a workflow on its default branch sends a job here:

- a job's `runs-on` uses the variable `CI_RUNS_ON`, or
- a job's `runs-on` asks for `self-hosted` and for one of this site's own labels (`runyard` by default), and for nothing these runners lack. Examples: `[self-hosted, runyard]`, `[self-hosted, Linux, X64, runyard]`.

What follows from a look:

- The plan lists what was found and why (`ci.yml: runs-on: [self-hosted, runyard]`), and `sync` asks before it adds a runner.
- Public repositories are never looked at.
- If a look fails (no network, `gh` signed out), nothing is changed. A missing answer must not remove a repository's runners.
- A repository that no longer wants these runners loses them at the next sync, while they are idle, like any repository the file stops declaring.

Among people, only the account `gh` is signed in as can be served as a whole: GitHub does not list another person's private repositories.

### Organizations

An organization named alone (`serve = ["example-lab"]`) gets runners of the organization, not of each repository. There is one set per host, registered into the organization's runner group `runyard`. The group decides which repositories may use the runners, and `sync` keeps it so:

- The group is created if it is missing, for selected repositories only and with public repositories refused.
- It selects exactly the organization's private repositories that want these runners (found as above). A repository that stops wanting them is taken out.
- A group that was opened, to all repositories or to public ones, is closed again.

These are settings of the organization, so the plan lists them first (`org     create runner group runyard in organization example-lab: ...`), and `sync` makes them only after you confirm. Also:

- You need to be an owner of the organization (`gh` with the scope `admin:org`).
- `CI_RUNS_ON` is set in each selected repository.
- `[repos."<org>/<repo>"]` for a repository of an organization that is served as a whole is an error: its runners are the organization's.
- Runners registered to an organization that the file does not serve are left alone.

On the host, the seat of the organization's runners follows the jobs queued in all repositories of its group. The host's read token for the organization needs one more permission to see the group ([Read tokens](#read-tokens)). If the host finds the group open to other or public repositories, `status` shows it in red and `doctor` fails. The job hooks refuse jobs of public repositories in any case.

### New repositories

The hosts notice what a sync has not yet seen. This needs a read token for the owner that has access to all of the owner's repositories (`runyard token set <owner>`).

Every 5 minutes, each host then looks for private repositories of the owner that have no runner on it and whose queued jobs its runners could take. `runyard status` shows them, for example `repositories without runners: example/new-model 2 queued (oldest 300 s)`, and `doctor` warns. Run `runyard sync` on your workstation to add their runners.

The host never registers a runner by itself. That needs administration rights on the repository, which stay with `gh` on your workstation.

## Checks before the plan

### The configuration repository

A host must not be made to match a declaration that is out of date, or that only one machine has. So `sync` first fetches the git repository that holds the file from `origin`, whether it goes on to change anything or not.

When the checkout is only behind origin's default branch, `sync` brings it forward and says so. "Only behind" means: on that branch, with no commit and no change of its own. This is a fast-forward, which loses nothing.

`sync` stops, changing nothing, in these cases:

| The checkout | What to do |
|---|---|
| is behind origin's default branch and has commits or changes of its own | deal with them, then `git pull --ff-only` |
| has changes that are not committed, or the file is not tracked by git | commit and push them, or `git stash` |
| is not on a branch that follows origin's default branch | `git switch main` |
| is fine, but another branch of origin has commits that change the file and are not on the default branch | merge them, or delete the branch |
| could not fetch origin | fix the connection, or see `--no-fetch` |

Also:

- Commits that are not pushed yet are only noted.
- `--no-fetch` goes on without fetching. The checks then use what was fetched before.
- Beyond that fast-forward, runyard never merges, commits or pushes the repository. Each message says what to run.
- A file outside a git repository with an `origin` is used with a warning that nothing was checked.

### The workstation's runyard

When a newer runyard is published for this workstation, the plan begins with it. "Newer" follows the line the workstation is on: a release looks for the latest release, a development build for the newest development build.

- After a yes (or with `--yes`), the newer runyard is installed after the same checks as `runyard update`, and the sync goes on with it.
- Without a yes, the hosts are planned with the runyard that runs.

When the default branch has a commit whose development build is still being made, `sync` and `runyard update --dev` wait for it, at most 15 minutes, and show where it stands. If it does not come in that time, or you press Ctrl-C, nothing is changed. A build that will not come, because its checks or its build failed, is named in the plan with the newest published one in its place.

### Local builds

The first lines say which runyard runs and where it comes from: a release, a development build, or built locally (`cargo install`, or `cargo build` in a checkout).

A locally built runyard shows the plan and changes no host, so that a checkout's work in progress never reaches the hosts by mistake. `--allow-local-build` uses it anyway.

### Address lookups

`doctor` on a host names the first public address past the host's router that jobs reach and that `deny-networks` does not cover. For such an address, `sync` asks rdap.org who holds it, to suggest the line to declare.

- The question is sent from your workstation, never from a host. The address goes to rdap.org and on to the registry.
- `sync --no-rdap`, or `RUNYARD_NO_RDAP=1`, sends nothing. The plan then says that no line is suggested.

## What sync changes

### On GitHub

`sync` checks that every declared repository exists, is visible to `gh`, and is private. A public repository is refused: anyone could run code on your hosts through a pull request. `sync` also stops when two declared hosts have the same machine name, because their runners would be named alike on GitHub. It stops as well when two hosts have the same `/etc/machine-id`, which means that one was copied from the other's disk. With `--host`, the other declared hosts are asked for both too. A machine that calls itself by another name than the file does is a warning.

Then, on GitHub, `sync` handles the repository variable `CI_RUNS_ON`:

- It sets the variable for the declared repositories, unless `runs-on = false`. The value is GitHub's labels (`self-hosted`, `Linux`, `X64`) and the labels of the repository's hosts (the setting `labels`). The hosts of one repository must agree on their labels.
- It deletes the variable for repositories that lose their runners on every host. Their new jobs then go to GitHub-hosted runners while the old runners finish theirs.

### On each host

Right after you confirm the plan, `sync` asks for the `sudo` password of each host to be changed, one host after another. It tries each password at once, on its own host only, so you correct a mistake before the next host is asked. What was typed before a question is dropped, and an empty answer is asked for once more. Enter alone at a repeated question leaves that host out, and the others go on. A host whose `sudo` needs no password is not asked for. After the last question, `sync` needs nobody: it copies what the hosts need (tokens, the new build) to all of them at the same time and says how far each is, starts every host's job, and then shows each job to its end.

`sync` makes one SSH connection to each host when it reads the host's state, and all its later commands share it (OpenSSH's `ControlMaster`, with a socket in a private directory in `/tmp`, whatever `~/.ssh/config` says about sharing). It ends with `sync`, also on Ctrl-C. `~/.ssh/config` is read once per host, for that connection: a `Match exec` there runs once per `sync` and host, not for every command. If the connection breaks off earlier, each command connects by itself and reads `~/.ssh/config` again. A host that cannot be connected to within 30 seconds is out of reach.

The password stays in the memory of `sync` and goes to `sudo` over SSH as input. It is never stored, never on a command line, and a password typed for one host is sent to that host only, also when several hosts have the same one. Without a terminal, `sync` asks for nothing, and changes only hosts whose `sudo` needs no password.

1. **runyard itself** is brought to the build the file names, before the other changes run. That is the latest release (`channel = "release"`, the default), the newest development build (`channel = "dev"`), or the one build of `version = "..."`.
   - Your workstation finds the build, checks it (SHA-256, build provenance) and sends it. The host checks it again and installs it with `runyard host install`. The install drains the runners, and takes the build back if it does not work.
   - A host is never taken to an older build unless `version` says so. The plan then says `downgrade`.
   - Between two syncs, a host on a channel installs new builds of that channel in its OS maintenance window. A `version` keeps it where it is.
   - Your workstation's own version does not matter here.
2. **Settings** that differ from the file are changed (`config set`). Lowering `max-concurrent-jobs` cuts no job: idle runners go offline first, and a runner with a job keeps it until the job ends.
3. **Runners the file does not declare** are removed, but only while idle.
   - A runner in the middle of a job is kept until the job ends, at most `--job-wait` (default `6h`). After that it is left for the next sync.
   - GitHub's removal tokens last an hour. If the token would expire meanwhile, the runner is unregistered locally, and the next sync deletes its registration on GitHub, by the registration's id. That sync also shows it as pending.
   - A runner whose registration another runner of the host holds is removed on the host only. This happens after a repository is renamed and served under its new name: runners are named after the machine, so the new name's runner takes the old one's registration over.
4. **Runners GitHub no longer has** are registered again. `sync` asks GitHub which runners each declared repository has, and plans `register` for each runner of the host that is missing there (deleted on GitHub, or by GitHub after 14 days offline). Such a runner cannot sign in; `doctor` shows it as rejected. A repository whose runners `gh` cannot read is named, and nothing is planned for it.
5. **Runners are added or removed** until each repository has as many as the host has seats (`max-concurrent-jobs`; 2 on a host without a limit). Only idle runners above that number are removed. One busy repository can then use every seat, and a runner on standby costs nothing, because its unit is stopped.

The work runs on the host as the transient unit `runyard-sync`. Closing your terminal or losing the connection does not stop it. `--watch` shows it again, and `status` on the host shows its state and the last result.

Tokens are fetched with `gh` on your workstation and sent into private files in `/dev/shm` on the host. They never appear on a command line.

### What sync leaves alone

- Hosts that are not in the file are never touched.
- A declared host that cannot be reached is skipped, and said so. The other hosts are changed, and the run ends with ✗ and exit code 1.
- Runners registered to an organization that the file does not serve are left alone.
- A host must run a runyard of the minor release before this one, or later. That is the oldest version a new version takes over. For an older host, `sync` names that version and stops. Install such a host again with `runyard init --host <host>`.

## Reading the result

Every run that changes something ends with one line per host, for example:

```
✓ node-alpha: 0.22.0 (abc1234), as declared (3 changes made)
✗ node-beta: ...
```

Then one line says where things stand, so that it can be acted on without reading what is above it: `✓ 2 hosts as declared`, or `✗ <what is wrong>. Next: <what to type>`. With one host, its line is the last line.

- The exit code agrees with the last line: 0 for ✓, 1 for ✗.
- `--verbose` shows what the plan sums up: each setting with its default and where it is declared, each repository, each check of a build.
- Without a terminal to ask (a script, a pipe), the plan is only shown, and the last line says `Next: runyard sync --yes`.

## Read tokens

A host asks GitHub which jobs are queued with a read token per owner. Without one, the host's runners take turns. The host also checks the build provenance of a new runyard with it. Without any read token it installs none by itself, and waits for `runyard sync`. Neither `init` nor `sync` gives a host a token, and `doctor` warns while one is missing.

```sh
runyard token set <owner> --host <host>
```

The token is asked for without echo. It is kept on the host in `/etc/runyard/tokens/<owner>`, readable by root only.

Create a fine-grained token at <https://github.com/settings/personal-access-tokens/new>:

- **Resource owner:** the owner.
- **Repository access:** all of the owner's repositories, or only those the host serves. Only with all repositories does the host notice [repositories a sync has not seen yet](#new-repositories).
- **Permissions:** Actions: read only. For an organization served as a whole, also the organization permission Self-hosted runners: read.
- **Expiry:** give it one. `status` and `doctor` say so from 14 days before it expires.

A leaked token lets someone read workflow runs and their logs, nothing more.

GitHub allows a user a number of requests an hour (5,000), counted over all of that user's tokens, hosts and tools. A token per host does not raise it. Each host therefore asks in a way that does not count when nothing changed, slows down as the limit runs low, and leaves the last twentieth of it alone. While all its seats have a job it asks every 80 seconds only, and again as soon as one ends. `status` shows what is left. If the limit is used up all the same, seats go by turns until GitHub counts again, and `status` and `doctor` warn about it for a day.

The hosts of the declaration divide the limit among them. `sync` writes to each host its place among them (`github-share`, such as `2/6`), so that six hosts each plan with a sixth of what is left and look one after the other, not at the same moment. A host plans with a quarter at most. The hosts do not talk to each other: when one is off, the others go on as before, and what it does not use is left to them. When you add or remove a host, run `sync` for all hosts, not for the new one alone. If hosts of another declaration use tokens of the same user, set `github-share` yourself in each host's `config`.
