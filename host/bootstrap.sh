#!/usr/bin/env bash
# Run the bootstrap in this session (not detached; `runyard update --host <host>` is the usual
# way): build runyard from this checkout, then run `runyard host bootstrap`.
#   usage: sudo bash host/bootstrap.sh [--prebuilt DIR] [--verbose] [--force] [--drain-timeout SECONDS]
set -euo pipefail
# --prebuilt DIR (first): the release's program, delivered by your machine (install-cli.sh)
pre=()
if [[ "${1:-}" == "--prebuilt" ]]; then
  pre=(--prebuilt "${2:?--prebuilt needs a directory}")
  shift 2
fi
bin="$(bash "$(dirname "${BASH_SOURCE[0]}")/install-cli.sh" "${pre[@]}" | tail -n 1)"
exec "${bin}" host bootstrap "$@"
