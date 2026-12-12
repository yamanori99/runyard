# Changelog

All notable changes to runyard are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a breaking change raises the minor version). Only releases are listed; changes between releases are in the pull requests.

## [0.17.1] - 2026-12-12

### Fixed

- `runyard update` and `install.sh` find the latest release with GitHub's API. The redirect of `.../releases/latest` that they followed is cached, and right after the first release it still pointed to `.../releases`, so `update` could not tell the latest release (`--release v0.17.0` worked).

## [0.17.0] - 2026-12-12

The first release. runyard is experimental: see the README for what has and has not been checked on a real host.

### What runyard does

- Runs self-hosted GitHub Actions runners for private repositories on your own Ubuntu 26.04 hosts (the release behind `ubuntu-latest`), driven over SSH from your machine (Linux or macOS). Tokens come from `gh` on your machine; a host keeps no GitHub credential except an optional read-only token per owner.
- `sync` makes the hosts match a declaration file kept in a private repository of your own: it registers and removes runners, sets the repository variable `CI_RUNS_ON`, and, for organizations, manages a runner group open to selected private repositories only. It shows its plan first and runs on the hosts to its end.
- Runners are named after their repository (`owner/repo #n`), run as their own users without sudo in a systemd slice per repository, and are cleaned up after every job. Public repositories and pull requests from forks are refused.
- A host runs at most as many jobs as it is set to; the seats go to the repositories whose jobs are queued (with a read token) or by turns. Each job gets an even share of memory (MemoryMax and MemoryHigh), CPU and disk I/O.
- Updates drain the runners first and never cut a job; an interrupted update starts the runners again. Nightly OS maintenance does the same before it reboots.
- `status`, `doctor`, `config`, `token`, `os-update` and `scratch` show, check and adjust a host.

### Releases

- Your machine and the hosts install releases: `runyard update` installs the latest release over itself, `runyard update --host <host>` gives a host the release you run, and `--release vX.Y.Z` names one. An archive is used only if it matches `SHA256SUMS`, its build provenance verifies, and its program reports the release build of the tag; the hosts check it again and build nothing.
- Development builds only when asked for (`--dev`); `runyard --version` says `dev build` for them, and `doctor` warns about one on a host.
- Binaries: Linux x86-64 (statically linked with musl) and macOS on Apple silicon, with `SHA256SUMS` and a signed build provenance. `install.sh` installs one with the same checks.

[0.17.1]: https://github.com/yamanori99/runyard/releases/tag/v0.17.1
[0.17.0]: https://github.com/yamanori99/runyard/releases/tag/v0.17.0
