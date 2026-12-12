#!/usr/bin/env bash
# Entry point of `lab-runner init --host <host>|update` on the host (also of lab-runner 0.6 and
# older on your machine): build runyard from this checkout (install-cli.sh), then let it run the
# update detached from this session (`lab-runner host update`; see src/host/run_update.rs).
#   usage: sudo bash host/run-update.sh [--follow | --cancel] [--color] [--utf8] [--verbose] [--force] [--drain-timeout S]
set -euo pipefail
bin="$(bash "$(dirname "${BASH_SOURCE[0]}")/install-cli.sh" | tail -n 1)"
exec "${bin}" host update "$@"
