# AGENTS.md

For coding agents and people changing runyard. Short on purpose: the design is in [docs/design.md](docs/design.md), the code and the tests in [docs/development.md](docs/development.md).

## Before a pull request

- `cargo fmt --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked --workspace`. CI runs these.
- `cargo xtask check-public --worktree`: Gitleaks, the denylist (`RUNYARD_DENYLIST`) and the Rust rules.
- The title and the body follow "What a pull request says" below.
- If the change touches the dependencies, also `cargo deny check` (deny.toml).
- If the change touches what runs on a host (`src/host/`, `host/`, the hooks), also `cargo xtask systemd-test` (Docker, privileged).
- Say what you did not check. A check printed as `NOT VERIFIED HERE` has not passed, and anything that only a real host can show has not been shown.

## Rules

- **The newest stable Rust.** `rust-toolchain.toml` names the one version that builds and checks runyard, and `rust-version` in `Cargo.toml` is the same (CI checks it). Dependabot proposes each new stable. That pull request also raises `rust-version`, fixes new clippy warnings and adds one line under Changed in `CHANGELOG.md` ("Building runyard takes Rust 1.10x"). Such a bump is no reason to release by itself. It goes out with the next release, a patch included, since the prebuilt binaries do not change for their users.
- **Linux and macOS.** The program uses Unix-only APIs. On Windows, develop in WSL2 (Ubuntu). The repository keeps LF line endings (`.gitattributes`).
- **English** in everything in the repository.
- **Output goes through `src/report/`.** A command sends events (a heading, ok, a warning, the verdict, ...) and the report lays them out. A host says them as JSON lines for the machine that asked.
  - `println!` and `eprintln!` are denied by clippy.
  - The lines another program reads (JSON, an id, `doctor --plain`, a workflow command) and a command's final error go through `src/out.rs`. A host's progress goes through `host::say`.
  - JSON for other programs (`status --json`, `doctor --json`) carries `"schema"`. Raise it when a field changes meaning or goes, and say so in the CHANGELOG as breaking. A new field does not raise it.
- **Rust, not shell.** Shell is only for the entry points that run before the program exists (`install.sh`, `host/bootstrap.sh`, `host/install-cli.sh`, `host/run-update.sh`) and one-line wrappers where a file must be a script.
- **No panics in the program.** `unwrap`, `expect`, `panic!` and indexing are denied (`src/lib.rs`). Failures are `Result` values that say what went wrong and why. Settings are read strictly, and unknown keys are refused.
- **Stand-ins behave like the real thing.** A fake command in tests must do what the real one does to its input (for example, systemd's expansion of `$` in a transient unit's command line).
- **Nothing personal or site-specific.** This includes host names, addresses, user names and repository names, in code, tests, examples and docs. Use reserved values: `example.com`, `192.0.2.0/24`, `198.51.100.0/24`, `2001:db8::/32`.
- **What a pull request says.** This repository is public: a pull request's title, body and comments, commit messages and release notes are read by anyone, and a squash merge copies the body into the commit message on main. They describe the change in the words of the code, and the case it handles as a test or a reading of the code shows it. They leave out what "Nothing personal or site-specific" names, what was seen on a real host (its journal, its status, amounts, timings, the build it ran) and the dates and times of events. Observations from real hosts stay in the operator's private notes. CI checks the title and body with `cargo xtask check-public --text` (`.github/workflows/pr-text.yml`), which catches only known names.
- **Never weaken a test to make it pass.** Do not skip, loosen or delete a test; fix the cause.
- **Safe by default on a host.** A running job is never cut. When a check cannot decide, it fails closed and says why in words that need no further explanation. Users are not asked to make safety decisions.
- **Versions.** Follow SemVer. Before 1.0, a breaking change raises the minor version.
  - Between releases, `main` carries the next minor version as a pre-release, as Julia does: for example `0.22.0-DEV` after `0.21.0`. `release-0.21` carries the next patch, `0.21.1-DEV`.
  - A version takes over hosts from the minor release before it (`OLDEST_FROM`, raised with the version by `cargo xtask release next-dev minor`). Code kept only for older hosts is removed after that.
  - `runyard-scheduler` stays at 0.1.0.
- **Branches.** Every change goes to `main` first. Each minor release X.Y.0 starts the branch `release-X.Y`, which makes the patch releases X.Y.Z. It is deleted when X.(Y+1).0 comes out: older minor versions get no fixes. `main` and `release-X.Y` are protected alike.
- **Every change in `CHANGELOG.md`.** A fix or a feature goes in its own pull request, which adds a line for a user under `## [Unreleased]`: `### Fixed` for a fix, `### Added` or `### Changed` for the rest (a breaking change says so). It does not change the version. A pull request that changes only the docs adds no line.
  - One sentence a line, with what a user sees; the reasons go in the pull request. A fix to something that is still under `[Unreleased]` edits the line of that change, since no release had the defect. A change that users do not notice adds no line.
  - Add the line under `## [Unreleased]` itself. When `[Unreleased]` has no `### Fixed` heading yet, add the heading there; the first `### Fixed` further down belongs to a published release.
  - `### Known issues` lists what is known to go wrong and how to get around it, in neutral words. It is no change, so it neither makes a release a minor nor is backported.
- **Releases.** A release is a pull request of its own, made when the maintainer decides, after the changes it lists are merged.
  1. The workflow Release PR makes it (`.github/workflows/release-pr.yml`; Actions → Release PR → Run). Run it on `main` for the minor release, and on `release-X.Y` for its next patch.
  2. The pull request sets the version that the `-DEV` leads to, in `Cargo.toml` and `Cargo.lock`. `0.22.0-DEV` becomes `0.22.0` on `main`, and `0.22.1-DEV` becomes `0.22.1` on `release-0.22`. A patch holds only fixes.
  3. It renames `[Unreleased]` to the version and date, and starts an empty `[Unreleased]`. The renamed section becomes the release notes, which end with a link to the commits since the last release.
  4. Merging it is the approval. The workflow then tags the commit, and `release.yml` publishes the release.
  5. Pull requests then put the branches on their next `-DEV`. After X.Y.0, `main` goes to X.(Y+1).0-DEV; the workflow creates `release-X.Y` at the tag, with a pull request to X.Y.1-DEV, and deletes the older `release-*`. After a patch X.Y.Z, `release-X.Y` goes to X.Y.(Z+1)-DEV.

  The workflow acts as the repository's GitHub App (variable `RELEASE_APP_ID`, secret `RELEASE_APP_PRIVATE_KEY` of the environment `release`, which only `main` and `release-*` may use), because nothing that `GITHUB_TOKEN` pushes starts a workflow.
- **Soak before the release.** A release starts from a development build that has updated a real host and run its jobs overnight. A host on `channel = "dev"` installs the newest build of `main` in its maintenance window. Before the Release PR, check on that host:
  - it runs the build of the commit the Release PR starts from (`runyard status --host <host>` names it);
  - `runyard doctor --host <host>` finds no failure;
  - the night's jobs ran.

  A fix found then goes to `main`, and the soak starts again from its build. The Release PR of a patch on `release-X.Y` is soaked the same way where a host follows that branch. Otherwise its fixes were soaked on `main`.
- **Fixes for the release branch.** A fix is made on `main`. Label its pull request `backport` before the merge; for one already merged, run the workflow Backport by hand on `main` with its number (Actions → Backport → Run). `.github/workflows/backport.yml` then cherry-picks it onto `release-X.Y` as a pull request there, with its CHANGELOG line under Fixed of that branch's `[Unreleased]`. Where the cherry-pick conflicts, or the pull request adds more than a fix to the CHANGELOG, the workflow says so on the pull request, and the backport is made by hand.
- **Pull requests to `main`.** Commits need no cryptographic signature. Do not sign with a key GitHub does not know, because GitHub then shows the commit as Unverified.
