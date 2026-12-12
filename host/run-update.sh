#!/usr/bin/env bash
# Entry point of `runyard init --host <host>|update` on the host (also of runyard 0.6 and
# older on your machine): build runyard from this checkout (install-cli.sh), then let it run the
# update detached from this session (`runyard host update`; see src/host/run_update.rs).
#   usage: sudo bash host/run-update.sh [--prebuilt DIR] [--follow | --cancel] [--color] [--utf8] [--verbose] [--force] [--drain-timeout S]
set -euo pipefail
# --prebuilt DIR (first): the release's program, delivered by your machine (install-cli.sh)
pre=()
if [[ "${1:-}" == "--prebuilt" ]]; then
  pre=(--prebuilt "${2:?--prebuilt needs a directory}")
  shift 2
fi
bin="$(bash "$(dirname "${BASH_SOURCE[0]}")/install-cli.sh" "${pre[@]}" | tail -n 1)"
exec "${bin}" host update "$@"
