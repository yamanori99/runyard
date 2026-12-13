# AGENTS.md

For coding agents and people changing runyard. Short on purpose: the design is in [docs/design.md](docs/design.md), the tests in [docs/testing.md](docs/testing.md).

## Before a pull request

- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets`, `cargo test --workspace`.
- `cargo xtask check-public --worktree`: Gitleaks, the denylist (`RUNYARD_DENYLIST`) and the Rust rules.
- If the change touches what runs on a host (`src/host/`, `host/`, the hooks), also `cargo xtask systemd-test` (Docker, privileged).
- Say what you did not check. A check printed as `NOT VERIFIED HERE` has not passed, and anything that only a real host can show has not been shown.

## Rules

- **The newest stable Rust.** `rust-toolchain.toml` names the one version that builds and checks runyard, and `rust-version` in `Cargo.toml` is the same (CI checks it). Dependabot proposes each new stable; that pull request also raises `rust-version`, fixes new clippy warnings and adds one line under Changed in `CHANGELOG.md` ("Building runyard takes Rust 1.10x"). Such a bump is no reason to release by itself: it goes out with the next release, a patch included, since the prebuilt binaries do not change for their users.
- **Linux and macOS.** The program uses Unix-only APIs. On Windows, develop in WSL2 (Ubuntu). The repository keeps LF line endings (`.gitattributes`).
- **English** in everything in the repository.
- **Rust, not shell.** Shell is only for the entry points that run before the program exists (`install.sh`, `host/bootstrap.sh`, `host/install-cli.sh`, `host/run-update.sh`) and one-line wrappers where a file must be a script.
- **No panics in the program.** `unwrap`, `expect`, `panic!` and indexing are denied (`src/lib.rs`). Failures are `Result` values that say what went wrong and why. Settings are read strictly, and unknown keys are refused.
- **Stand-ins behave like the real thing.** A fake command in tests must do what the real one does to its input (for example, systemd's expansion of `$` in a transient unit's command line).
- **Nothing personal or site-specific.** This includes host names, addresses, user names and repository names, in code, tests, examples and docs. Use reserved values: `example.com`, `192.0.2.0/24`, `198.51.100.0/24`, `2001:db8::/32`.
- **Never weaken a test to make it pass.** Do not skip, loosen or delete a test; fix the cause.
- **Safe by default on a host.** A running job is never cut. When a check cannot decide, it fails closed and says why in words that need no further explanation. Users are not asked to make safety decisions.
- **Versions.** Follow SemVer (before 1.0, a breaking change raises the minor version). Between releases, `main` carries the next minor version as a pre-release, for example `0.21.0-DEV` after `0.20.0`, as Julia does. `runyard-scheduler` stays at 0.1.0.
- **Branches.** `main` only: every change and every release comes from it. Older minor versions get no fixes.
- **Every change in `CHANGELOG.md`.** A fix or a feature goes in its own pull request, which adds a line for a user under `## [Unreleased]`: `### Fixed` for a fix, `### Added` or `### Changed` for the rest (a breaking change says so). It does not change the version. The section then tells what the next release is: only Fixed means a patch, anything else the next minor.
- **Releases.** A release is a pull request of its own, after the changes it lists are merged, when the maintainer decides, made by the workflow Release PR (`.github/workflows/release-pr.yml`; Actions → Release PR → Run, or `gh workflow run release-pr.yml -f kind=auto`). It sets the version in `Cargo.toml` (and `Cargo.lock`): a minor drops `-DEV` (`0.22.0-DEV` becomes `0.22.0`); a patch, when `[Unreleased]` holds only fixes, is the last release's next patch (`0.21.1`, from `main` as it is). It renames `[Unreleased]` to the version and date, which become the release notes ending with a link to the commits since the last release, and starts an empty `[Unreleased]`. Merging it is the approval: the workflow then tags the commit, release.yml publishes the release, and a pull request puts `main` back on the next minor's `-DEV` version (`0.23.0-DEV` after `0.22.0`, `0.22.0-DEV` again after `0.21.1`). The workflow acts as the repository's GitHub App (variable `RELEASE_APP_ID`, secret `RELEASE_APP_PRIVATE_KEY`), because nothing that `GITHUB_TOKEN` pushes starts a workflow.
- **Urgent fixes when `main` has features.** Only when a host needs a fix before the next minor and `[Unreleased]` already holds more than fixes: a branch `release-X.Y` from the tag `vX.Y.Z`, the fix cherry-picked from `main` (fixed there first), and a release pull request to that branch for `vX.Y.(Z+1)`. The branch is deleted once `X.(Y+1).0` is out.
- **Pull requests to `main`.** Commits need no cryptographic signature. Do not sign with a key GitHub does not know, because GitHub then shows the commit as Unverified.
