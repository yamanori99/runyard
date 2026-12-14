# The declaration and sync

`runyard sync` makes the hosts match a declaration file kept apart from runyard, normally in a private repository of your own. Everything that belongs to your site (host names, repositories, limits, labels) lives there, not in runyard.

```sh
git clone <your private configuration repository> ~/.config/runyard
runyard sync                 # shows the plan, asks once (y/N), then changes the hosts
runyard sync --yes           # the same without asking (scripts)
runyard sync --watch         # shows the sync running on the hosts (or how the last one ended)
runyard sync --cancel        # stops it (and an install of runyard) after the step it is in
```

The file is `--file`, else `$RUNYARD_FILE`, else `~/.config/runyard/runyard.toml` (`$XDG_CONFIG_HOME` is honoured). `sync` is the only command that changes a host; `runyard update` changes only your workstation.

## The file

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
version = "0.21.0"                      # keep this build (also an older one; dev@<commit> too)

# settings of one repository, wherever it is served (optional)
[repos."example/weather-model-dev"]
labels = "gpu"                          # extra labels for these runners
runs-on = true                          # set CI_RUNS_ON on the repository (default true)
```

### Serving an owner's repositories without listing them

```toml
exclude = ["example/scratch"]           # never served, even when found

[defaults]
serve = ["example"]                     # every host without its own serve

[hosts.node-alpha]
serve = ["example", "example/shared-tool"]   # an owner, or <owner>/<repo>
```

`serve` names what a host serves: `<owner>/<repo>` is that repository, and an owner alone is every private, unarchived repository of the owner that wants these runners. At each `sync`, runyard looks through those repositories with `gh` on your workstation and takes the ones whose workflows on the default branch send a job here, or whose variable `CI_RUNS_ON` is set:

- a job's `runs-on` uses the variable `CI_RUNS_ON`, or
- a job's `runs-on` asks for `self-hosted`, for one of this site's own labels (`runyard` by default), and for nothing these runners lack (`[self-hosted, runyard]`, `[self-hosted, Linux, X64, runyard]`).

The plan lists what was found and why (`ci.yml: runs-on: [self-hosted, runyard]`), and `sync` asks before it adds a runner. Public repositories are never looked at. If a look fails (no network, gh signed out), nothing is changed: a missing answer must not remove a repository's runners. A repository that no longer wants these runners loses them at the next sync, while they are idle, like any repository the file stops declaring.

Only the account `gh` is signed in as can be served as a whole among people: GitHub does not list another person's private repositories.

An organization named alone (`serve = ["example-lab"]`) gets runners of the organization, not of each repository: one set per host, registered into the organization's runner group `runyard`. The group decides which repositories may use them, and sync keeps it so:

- it is created if missing, with "selected repositories" only and public repositories refused;
- it selects exactly the organization's private repositories that want these runners (found as above), and no others; a repository that stops wanting them is taken out;
- a group that was opened (to all repositories, or to public ones) is closed again.

These are settings of the organization, so the plan lists them first (`org     create runner group runyard in organization example-lab: ...`) and `sync` makes them only after you confirm. You need to be an owner of the organization (gh with `admin:org`). `CI_RUNS_ON` is set in each selected repository. Settings in `[repos."<org>/<repo>"]` for a repository of an organization that is served as a whole are an error (its runners are the organization's). Runners registered to an organization that the file does not serve are left alone, as before.

On the host, the seat of the organization's runners follows the jobs queued in all repositories of its group. The host's read token for the organization needs, besides Actions: read on its repositories, the organization permission "Self-hosted runners: Read" to see the group. If the host finds the group open to other or public repositories, `status` shows it in red and `doctor` fails; the job hooks refuse jobs of public repositories in any case.

`[repos."<owner>/<repo>"]` sets the details (`labels`, `runs-on`) of a repository that `serve` names or finds; which hosts run it is said by `serve` alone. Settings of a repository that no host serves do nothing, and `sync` says so.

The hosts notice what a sync has not yet seen. With a read token for the owner (`runyard token set <owner>`, given access to all of the owner's repositories), each host looks every 5 minutes for private repositories of the owner with no runner on it whose queued jobs its runners could take. `runyard status` then shows `repositories without runners: example/new-model 2 queued (oldest 300 s)` and `doctor` warns; run `runyard sync` here to add their runners. The host never registers a runner by itself: that needs administration rights on the repository, which stay with `gh` on your workstation.

Every key is checked when the file is read: an unknown key, a setting out of range or a repository listed twice are errors that name the line's table, and nothing is changed. The settings are those of `runyard config list` (`max-concurrent-jobs`, `min-free-gib`, `memory-per-job`, `allow-networks`, `deny-networks`, `job-network`, `expected-services`, `labels`, `stale-after-hours`, `os-update`, `os-update-window`, `os-update-days`, `os-update-offset`); `true` and `false` stand for on and off. A setting runyard no longer has stops `sync` with the lines to delete: `slot-wait-seconds` and `pause-when-full` (retired in 0.19), and `[[repo]]` (0.22), for which it writes out the `serve` lines to put in its place. One that was quietly ignored would leave the file saying what does not happen.

**Nothing changes behavior unseen.** For each host, the plan lists every setting that differs from runyard's defaults, with where it comes from (`[defaults.config]` or `[hosts.<name>.config]`); `runyard status` and `doctor` list the same on the host. A setting the file does not declare is the default: a value changed on the host by hand (`runyard config set`) is planned back to the default, with a note saying so (declare it to keep it).

## The configuration repository is checked first

A host must not be made to match a declaration that is out of date, or that only one machine has. So `sync` (whether it changes anything or not) first fetches the git repository that holds the file from `origin`. When the checkout is only behind origin's default branch (on that branch, with no commit and no change of its own), `sync` brings it forward (a fast-forward, which loses nothing) and says so. It stops, changing nothing, when:

- the checkout is behind origin's default branch and has commits or changes of its own (`git pull --ff-only` after you have dealt with them);
- it has changes that are not committed, or the file is not tracked by git (commit and push them, or `git stash`);
- it is not on a branch that follows origin's default branch (`git switch main`);
- another branch of origin has commits that change the file and are not on the default branch (merge them, or delete the branch);
- origin could not be fetched.

Commits that are not pushed yet are only noted. `--no-fetch` goes on without fetching, with the checks against what was fetched before. Beyond that fast-forward, runyard never merges, commits or pushes the repository, and each message says what to run.

## This workstation's runyard first

When a newer runyard is published for this workstation, on the line it is on (a release: the latest release; a development build: the newest development build), the plan begins with it. After a yes (or with `--yes`) it is installed, after the same checks as `runyard update`, and the sync goes on with it; without one, the hosts are planned with the runyard that runs. When the default branch has a commit whose development build is still being made, `sync` (and `runyard update --dev`) waits for it, at most 15 minutes, and says so; Ctrl-C ends the wait and uses the newest published one. A file outside a git repository with an `origin` is used with a warning that nothing was checked.

Every run that changes something ends with one line per host (`✓ node-alpha: 0.22.0 (abc1234), as declared (3 changes made)`, `✗ node-beta: ...`), then one line that says where things stand, so that it can be acted on without reading what is above it: `✓ 2 hosts as declared`, or `✗ <what is wrong>. Next: <what to type>`. With one host, its line is the last line. `--verbose` shows what the plan sums up: each setting with its default and where it is declared, each repository, each check of a build. The exit code agrees with it (0 for ✓, 1 for ✗). Without a terminal to ask (a script, a pipe), the plan is only shown and the last line says `Next: runyard sync --yes`.

## What the changes are

For each host the file names, in one SSH session (sudo asks for the password once per host):

1. **Settings** that differ from the file are changed (`config set`). Lowering `max-concurrent-jobs` cuts no job: idle runners go offline first, a runner with a job keeps it until the job ends.
2. **Runners the file does not declare** are removed, but only while idle. A runner in the middle of a job is kept until the job ends, at most `--job-wait` (default `6h`); then it is left for the next sync. If the removal token would expire meanwhile (GitHub's tokens last an hour), the runner is unregistered locally and its GitHub record is deleted by the next sync, which also shows it as pending.
3. **Repositories whose runners differ from the host's seats** get runners added, or idle runners above that number removed. A repository always gets as many runners as the host has seats (`max-concurrent-jobs`; 2 on a host without a limit), so that one busy repository can use every seat; a runner on standby costs nothing (its unit is stopped).
4. **runyard itself** is brought to the build the file names, before the other changes run: the latest release (`channel = "release"`, the default), the newest development build (`channel = "dev"`), or the one build of `version = "..."`. Your workstation finds that build, checks it (SHA-256, build provenance) and sends it; the host checks it again and installs it with `runyard host install`, which drains the runners and takes the build back if it does not work. A host is never taken to an older build unless `version` says so; then the plan says `downgrade`. Between two syncs a host installs new builds of its channel in its OS maintenance window; a `version` keeps it where it is. Your workstation's own version does not matter here. A host before 0.21 is updated by its bootstrap, as before.

The work runs on the host as the transient unit `runyard-sync`, so closing your terminal or losing the connection does not stop it; `--watch` shows it again, `status` on the host shows its state and the last result. Tokens are fetched with `gh` on your workstation and sent into private files in `/dev/shm` on the host; they never appear on a command line. Before anything is changed, `sync` checks that every declared repository exists, is visible to `gh`, and is private (a public repository is refused: anyone could run code on your hosts through a pull request).

On GitHub, before the hosts are changed, `sync` sets the repository variable `CI_RUNS_ON` for the declared repositories (unless `runs-on = false`) to GitHub's labels and the labels of their hosts (the setting `labels`; hosts of one repository must agree), and deletes it for repositories that lose their runners on every host, so that their new jobs go to GitHub-hosted runners while the old runners finish theirs.

Hosts that are not in the file are never touched. Runners registered to an organization that the file does not serve are left alone. A host must run runyard 0.21.0 or later (the oldest a new version takes over); `sync` says so and stops for an older host (`runyard init --host <host>` first).

## Read tokens

A host asks GitHub which jobs are queued with a read token per owner: `runyard token set <owner> --host <host>` (asked for without echo, kept in `/etc/runyard/tokens/<owner>`, root only). Create a fine-grained token at <https://github.com/settings/personal-access-tokens/new> with the owner as resource owner, all its repositories (or those the host serves), and Actions: read only; for an organization served as a whole, also the organization permission Self-hosted runners: read. Give it an expiry: `status` and `doctor` say from 14 days before. A leaked token lets someone read workflow runs and their logs, nothing more.

## The keep-private badge

`sync` suggests the badge for each served repository whose README lacks it, in the style of the README's other shields.io badges ([README](../README.md#keep-your-repositories-private) says why). The styles:

| Style | Badge |
|---|---|
| `flat` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `flat-square` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat-square&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `plastic` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=plastic&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `for-the-badge` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=for-the-badge&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |
| `social` | ![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=social&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0iYmxhY2siIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D) |

```markdown
[![runyard CI: Do not publish](https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D)](https://github.com/yamanori99/runyard#keep-your-repositories-private)
```

```html
<a href="https://github.com/yamanori99/runyard#keep-your-repositories-private"><img alt="runyard CI: Do not publish" src="https://img.shields.io/badge/runyard%20CI-Do%20not%20publish-FFD500?style=flat&labelColor=111111&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI%2BPHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0xMiAxYTUgNSAwIDAgMC01IDV2NEg1djEzaDE0VjEwaC0yVjZhNSA1IDAgMCAwLTUtNXptLTMgOVY2YTMgMyAwIDAgMSA2IDB2NHoiLz48L3N2Zz4%3D"></a>
```
