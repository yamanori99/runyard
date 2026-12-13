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
- **Versions.** Follow SemVer (before 1.0, a breaking change raises the minor version). Between releases, `main` carries the next minor version as a pre-release, for example `0.22.0-DEV` after `0.21.0`, as Julia does, and `release-0.21` the next patch, `0.21.1-DEV`. `runyard-scheduler` stays at 0.1.0.
- **Branches.** Every change goes to `main` first. Each minor release X.Y.0 starts the branch `release-X.Y`, which makes the patch releases X.Y.Z and is deleted when X.(Y+1).0 comes out: older minor versions get no fixes. Both are protected alike.
- **Every change in `CHANGELOG.md`.** A fix or a feature goes in its own pull request, which adds a line for a user under `## [Unreleased]`: `### Fixed` for a fix, `### Added` or `### Changed` for the rest (a breaking change says so). It does not change the version. `### Known issues` lists what is known to go wrong and how to get around it, in neutral words; it is no change, so it neither makes a release a minor nor is backported.
- **Releases.** A release is a pull request of its own, after the changes it lists are merged, when the maintainer decides, made by the workflow Release PR (`.github/workflows/release-pr.yml`; Actions → Release PR → Run on `main` for the minor release, on `release-X.Y` for its next patch). It sets the version that the `-DEV` leads to in `Cargo.toml` (and `Cargo.lock`): `0.22.0-DEV` becomes `0.22.0` on `main`, `0.22.1-DEV` becomes `0.22.1` on `release-0.22` (a patch holds only fixes). It renames `[Unreleased]` to the version and date, which become the release notes ending with a link to the commits since the last release, and starts an empty `[Unreleased]`. Merging it is the approval: the workflow then tags the commit, release.yml publishes the release, and pull requests put the branch on its next `-DEV`. After X.Y.0 that is `main` on X.(Y+1).0-DEV, and the workflow creates `release-X.Y` at the tag (with a pull request to X.Y.1-DEV) and deletes the older `release-*`; after a patch X.Y.Z, `release-X.Y` on X.Y.(Z+1)-DEV. The workflow acts as the repository's GitHub App (variable `RELEASE_APP_ID`, secret `RELEASE_APP_PRIVATE_KEY`), because nothing that `GITHUB_TOKEN` pushes starts a workflow.
- **Fixes for the release branch.** A fix is made on `main`. Label its pull request `backport` (before or after the merge): `.github/workflows/backport.yml` cherry-picks it onto `release-X.Y` as a pull request there, with its CHANGELOG line under Fixed of that branch's `[Unreleased]`. Where the cherry-pick conflicts, or the pull request adds more than a fix to the CHANGELOG, it says so on the pull request, and the backport is made by hand.
- **Pull requests to `main`.** Commits need no cryptographic signature. Do not sign with a key GitHub does not know, because GitHub then shows the commit as Unverified.
