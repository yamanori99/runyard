#!/usr/bin/env bash
# Run the bootstrap in this session (not detached; `lab-runner update --host <host>` is the usual
# way): build lab-runner from this checkout, then run `lab-runner host bootstrap`.
#   usage: sudo bash host/bootstrap.sh [--verbose] [--force] [--drain-timeout SECONDS]
set -euo pipefail
bin="$(bash "$(dirname "${BASH_SOURCE[0]}")/install-cli.sh" | tail -n 1)"
exec "${bin}" host bootstrap "$@"
