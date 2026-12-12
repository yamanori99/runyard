# Caches under the clean-every-job policy (Julia, JETLS)

Every job starts with an empty home directory and an empty tool cache, as on a GitHub-hosted runner, so speed comes from workflow-side caches. This page records how those caches interact with the hooks. Each statement says how it was checked. Nothing here has been confirmed by a run on a real host yet.

## Order of events in a job

1. "Set up job": the runner downloads the actions, then runs the job-started hook (fork check, disk check, empty home and temp directories, wait for a job slot). Nothing of the job has run yet, so there is nothing of it to lose.
2. The job's steps, for example `setup-julia`, `julia-actions/cache` (restore), tests.
3. Post steps in reverse order, for example the save step of `julia-actions/cache` and of `actions/cache`.
4. The job-completed hook, which deletes the depot, the tool cache and the rest.

The cache is therefore saved before anything is deleted. Checked in the runner's source (post steps are kept on a stack and the hook is pushed first: actions/runner, `JobExtension.cs`, `ExecutionContext.cs`; design.md section 3.1). Not yet confirmed by a real job.

The hooks set no environment for the job: they do not write `GITHUB_ENV` or `GITHUB_PATH`, and what they export stays in their own process (checked by reading `host/hooks/`). `HOME` is the runner user's home, `/srv/lab-runner/<instance>`, and the depot is the default `~/.julia` unless the workflow sets `JULIA_DEPOT_PATH`.

## julia-actions/cache

Read in the action's source (`src/main.ts`, `src/post.ts`, default branch on 2026-12-11):

- It caches `artifacts`, `packages`, `registries`, `compiled`, `logs` and `cache` (the object cache of Julia 1.14 and later) under the depot, and `scratchspaces` unless `cache-scratchspaces: false`. It does not cache `bin` or `environments`.
- The depot is `JULIA_DEPOT_PATH` (first entry) if set, otherwise `~/.julia`, with `~` taken from the runner user's home. All of it lies under the home directory, so it is both deleted between jobs and restored by the action.
- The key is `<prefix><name>;os=<runner.os>;<matrix>;run_id=...`. It contains neither the host name nor the CPU, so a GitHub-hosted runner and a runyard host share caches. Inferred, not tested: precompiled files built for another CPU are rejected by Julia and built again, which costs time but is not an error.
- It skips restoring `registries` when the directory already exists. With an empty home at job start that never happens here.
- Its post step runs `julia` (for `Pkg.gc()`), which still exists at that point, because the tool cache is deleted only by the job-completed hook.

## JETLS installed as a Pkg app

A workflow that installs JETLS with `Pkg.Apps.add(url=..., rev=<date tag>)` and runs `jetls check`:

- Where it writes: the launcher `~/.julia/bin/jetls`, the app environment under `~/.julia/environments/apps/`, and packages, artifacts and precompiled files in the usual depot directories. All under `~/.julia`, so all deleted between jobs.
- Its own caches: a search of JETLS's `src/` (commit a12fa82, 2026-12-11) for depot, scratch space, home directory and temporary directory use found nothing. So no persistent cache outside the depot is expected; `cache-scratchspaces: false` in the workflow loses nothing. This is a text search, not a run.
- What `julia-actions/cache` saves of it: the packages and precompiled files, not the launcher or the app environment. `Pkg.Apps.add` therefore runs in every job (it resolves again and fetches the JETLS repository again), on GitHub-hosted runners in the same way. It is fast when packages and compiled files come from the cache.
- The launcher contains the path of the `julia` it was installed with (`JULIA_APPS_JULIA_CMD`), which lies in the tool cache. Both are deleted together, so a launcher never outlives its Julia.

If the repeated `Pkg.Apps.add` matters, the launcher and the app environment can be cached as well. Untested sketch (the key must change with the JETLS tag and the Julia version, because the launcher embeds the Julia path):

```yaml
- uses: actions/cache@v5
  with:
    path: |
      ~/.julia/bin
      ~/.julia/environments/apps
    key: jetls-${{ runner.os }}-julia-1.13-${{ hashFiles('.github/jetls-rev') }}
```

## What to check on the first real runs

- The job log of the cache action: "Cache restored" in the second run of the same branch, and a save in its post step.
- The post step of the cache runs before the lines of the job-completed hook.
- `jetls version` prints the tag of `.github/jetls-rev`.
- With three jobs at once: the third job's "Set up job" shows the wait for a job slot, and its timeout (`timeout-minutes: 40` for JETLS) still leaves room. The wait counts towards the job's timeout.
