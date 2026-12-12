#!/usr/bin/env bash
# Stage 0: build the runyard program from this checkout, so that it can do everything else.
# It cannot be part of the program, because it builds it. Run as root; host/run-update.sh and
# host/bootstrap.sh call it. Rust is installed into a temporary directory with the official
# rustup-init (checked against its published SHA-256) and deleted afterwards, so the host keeps no
# toolchain. The build goes to /opt/lab-runner/build/lab-runner and is skipped when that file was
# built from the same source. Nothing in use is replaced here: the program becomes the host's
# runyard (and lab-runner) only when the bootstrap switches to its release, with the runners drained.
# Prints the path of the program on its last line.
#   usage: sudo bash host/install-cli.sh [--force]
set -euo pipefail
say() { echo "install-cli: $*" >&2; }
die() { say "$*"; exit 1; }

[[ "${EUID}" -eq 0 ]] || die "must run as root"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# The package is at the top of the checkout since 0.8.0 (cli/ before).
if [[ -f "${repo}/Cargo.toml" && -d "${repo}/src" ]]; then
  manifest="${repo}/Cargo.toml" bin=runyard sources=(src host build.rs Cargo.toml Cargo.lock)
elif [[ -f "${repo}/cli/Cargo.toml" ]]; then
  manifest="${repo}/cli/Cargo.toml" bin=lab-runner sources=(cli host)
else
  die "${repo}/Cargo.toml missing; is ${repo} a full checkout? (git -C ${repo} sparse-checkout disable)"
fi
out_dir=/opt/lab-runner/build
out="${out_dir}/lab-runner"
install -d -m 0755 /opt/lab-runner "${out_dir}"
# One build at a time (two updates started together).
exec 8> "${out_dir}/.lock"
flock 8

digest="$(cd "${repo}" && find "${sources[@]}" -type f -not -path 'cli/target/*' -not -path 'target/*' -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)"
if [[ "${1:-}" != "--force" && -x "${out}" && "$(cat "${out_dir}/source.sha256" 2>/dev/null)" == "${digest}" ]] && "${out}" --version >/dev/null 2>&1; then
  say "already built from this source: $("${out}" --version)"
  echo "${out}"
  exit 0
fi

# A C linker: absent on a fresh Ubuntu Server (packages.txt brings build-essential later).
if ! command -v cc >/dev/null 2>&1; then
  say "installing a C compiler and linker for the build (gcc, libc6-dev)"
  DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 -o Acquire::Retries=5 install -y --no-install-recommends gcc libc6-dev >&2 \
    || { apt-get -o DPkg::Lock::Timeout=600 update >&2 && DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 install -y --no-install-recommends gcc libc6-dev >&2; } \
    || die "could not install gcc; nothing was changed"
fi

tmp="$(mktemp -d /var/tmp/lab-runner-build.XXXXXXXX)"
trap 'chmod -R u+w "${tmp}" 2>/dev/null; rm -rf "${tmp}"' EXIT
export RUSTUP_HOME="${tmp}/rustup" CARGO_HOME="${tmp}/cargo" CARGO_TARGET_DIR="${tmp}/target" CARGO_NET_RETRY=5 RUSTUP_MAX_RETRIES=5
# What rustup-init and cargo print goes to a log, shown only when a step fails.
log="${tmp}/build.log"
show_log() { say "its output (last 40 lines):"; tail -n 40 "${log}" >&2; }
base="https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu"
CURL=(curl -fsSL --retry 5 --retry-delay 5 --retry-all-errors --connect-timeout 20)
say "downloading rustup-init into ${tmp}"
"${CURL[@]}" -o "${tmp}/rustup-init" "${base}/rustup-init"
want="$("${CURL[@]}" "${base}/rustup-init.sha256" | cut -d' ' -f1)"
[[ "${want}" =~ ^[0-9a-f]{64}$ ]] || die "could not read the published SHA-256 of rustup-init"
echo "${want}  ${tmp}/rustup-init" | sha256sum -c - >/dev/null || die "rustup-init SHA-256 mismatch; stopped"
chmod +x "${tmp}/rustup-init"
for attempt in 1 2 3; do
  "${tmp}/rustup-init" -y --quiet --no-modify-path --profile minimal --default-toolchain stable >> "${log}" 2>&1 && break
  [[ "${attempt}" -eq 3 ]] && { show_log; die "could not install the Rust toolchain (network?); nothing was changed"; }
  say "installing the Rust toolchain failed (attempt ${attempt} of 3); trying again in $((attempt * 15)) s"
  sleep $((attempt * 15))
done
say "Rust $("${CARGO_HOME}/bin/rustc" --version | cut -d' ' -f2) installed for the build"
say "building ${bin} (a few minutes on a small machine)"
"${CARGO_HOME}/bin/cargo" build --quiet --release --locked --manifest-path "${manifest}" --bin "${bin}" >> "${log}" 2>&1 \
  || { show_log; die "the build failed; nothing was changed"; }
install -m 0755 "${CARGO_TARGET_DIR}/release/${bin}" "${out}.new"
"${out}.new" --version >/dev/null || die "the new build does not run; nothing was changed"
mv -f "${out}.new" "${out}"
echo "${digest}" > "${out_dir}/source.sha256"
say "built $("${out}" --version); removed the temporary toolchain"
echo "${out}"
