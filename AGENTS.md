# AGENTS.md

For coding agents and people changing runyard. Short on purpose: the design is in [docs/design.md](docs/design.md), the tests in [docs/testing.md](docs/testing.md).

## Before a pull request

- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets`, `cargo test --workspace`.
- `cargo xtask check-public --worktree`: Gitleaks, the denylist (`RUNYARD_DENYLIST`) and the Rust rules.
- If the change touches what runs on a host (`src/host/`, `host/`, the hooks), also `cargo xtask systemd-test` (Docker, privileged).
- Say what you did not check. A check printed as `NOT VERIFIED HERE` has not passed, and anything that only a real host can show has not been shown.

## Rules

- **English** in everything in the repository.
- **Rust, not shell.** Shell is only for the entry points that run before the program exists (`install.sh`, `host/bootstrap.sh`, `host/install-cli.sh`, `host/run-update.sh`) and one-line wrappers where a file must be a script.
- **No panics in the program.** `unwrap`, `expect`, `panic!` and indexing are denied (`src/lib.rs`). Failures are `Result` values that say what went wrong and why. Settings are read strictly, and unknown keys are refused.
- **Stand-ins behave like the real thing.** A fake command in tests must do what the real one does to its input (for example, systemd's expansion of `$` in a transient unit's command line).
- **Nothing personal or site-specific.** This includes host names, addresses, user names and repository names, in code, tests, examples and docs. Use reserved values: `example.com`, `192.0.2.0/24`, `198.51.100.0/24`, `2001:db8::/32`.
- **Never weaken a test to make it pass.** Do not skip, loosen or delete a test; fix the cause.
- **Safe by default on a host.** A running job is never cut. When a check cannot decide, it fails closed and says why in words that need no further explanation. Users are not asked to make safety decisions.
- **Versions.** Follow SemVer (before 1.0, a breaking change raises the minor version). Between releases, `main` carries the next minor version as a pre-release, for example `0.21.0-DEV` after `0.20.0`, as Julia does. `runyard-scheduler` stays at 0.1.0.
- **Releases apart from changes.** A fix or a feature goes in its own pull request, which changes neither the version nor `CHANGELOG.md`; its description says in one line what changes for a user, for the release notes. A release is a pull request of its own: it drops `-DEV` from the version in `Cargo.toml` (and `Cargo.lock`) and writes its `CHANGELOG.md` section, which becomes the release notes. It comes after the changes it lists are merged, and the maintainer decides when. The maintainer pushes the tag after the release pull request is merged; right after it, a pull request moves `main` to the next `-DEV` version.
- **Urgent fixes to a release.** Only for a fix a host needs before the next release: a branch `release-X.Y` from the tag `vX.Y.Z`, the fix cherry-picked from `main` (fixed there first), and a release pull request to that branch for `vX.Y.(Z+1)`. `main` keeps its `-DEV` version.
- **Pull requests to `main`.** Commits need no cryptographic signature. Do not sign with a key GitHub does not know, because GitHub then shows the commit as Unverified.
