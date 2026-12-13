#!/usr/bin/env bash
# Stage 0: build the runyard program from this checkout, so that it can do everything else.
# It cannot be part of the program, because it builds it. Run as root; host/run-update.sh and
# host/bootstrap.sh call it. Rust is installed into a temporary directory with the official
# rustup-init (checked against its published SHA-256) and deleted afterwards, so the host keeps no
# toolchain. The build goes to /opt/runyard/build/runyard and is skipped when that file was
# built from the same source. Nothing in use is replaced here: the program becomes the host's
# runyard (and runyard) only when the bootstrap switches to its release, with the runners drained.
# Prints the path of the program on its last line.
# With --prebuilt DIR (`runyard init` or `runyard sync` from your machine): nothing is built. DIR holds
# the Linux archive of a release or of the development build, its SHA256SUMS and the file `tag`
# (vX.Y.Z, or dev@<commit>), checked on your machine (SHA-256 and build provenance) and again
# here: the archive must match SHA256SUMS, the checkout must be at the tag (or the commit), and the
# program must report that release (or a development build) and the checkout's commit.
# A detached checkout (a release or a development build) is never built: its program comes with
# --prebuilt.
#   usage: sudo bash host/install-cli.sh [--prebuilt DIR] [--force]
set -euo pipefail
say() { echo "install-cli: $*" >&2; }
die() { say "$*"; exit 1; }

[[ "${EUID}" -eq 0 ]] || die "must run as root"
prebuilt=""
if [[ "${1:-}" == "--prebuilt" ]]; then
  prebuilt="${2:?--prebuilt needs a directory}"
  shift 2
fi
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# The package is at the top of the checkout since 0.8.0 (cli/ before).
if [[ -f "${repo}/Cargo.toml" && -d "${repo}/src" ]]; then
  manifest="${repo}/Cargo.toml" bin=runyard sources=(src host build.rs Cargo.toml Cargo.lock)
elif [[ -f "${repo}/cli/Cargo.toml" ]]; then
  manifest="${repo}/cli/Cargo.toml" bin=runyard sources=(cli host)
else
  die "${repo}/Cargo.toml missing; is ${repo} a full checkout? (git -C ${repo} sparse-checkout disable)"
fi
out_dir=/opt/runyard/build
out="${out_dir}/runyard"
install -d -m 0755 /opt/runyard "${out_dir}"
# One build at a time (two updates started together).
exec 8> "${out_dir}/.lock"
flock 8

git_() { git -c safe.directory='*' -C "${repo}" "$@"; }
head="$(git_ rev-parse HEAD)" || die "${repo} is not a git checkout"
digest="$(cd "${repo}" && find "${sources[@]}" -type f -not -path 'cli/target/*' -not -path 'target/*' -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)"
if [[ -n "${prebuilt}" ]]; then
  tag="$(cat "${prebuilt}/tag" 2>/dev/null || true)"
  if [[ "${tag}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    git_ tag --points-at HEAD | grep -qxF "${tag}" || die "the checkout ${repo} is at ${head:0:7}, not at ${tag}; nothing was changed"
    name="runyard-${tag}-x86_64-unknown-linux-musl"
    expect="runyard ${tag#v} (${head:0:7})"
    what="release ${tag}"
  elif [[ "${tag}" =~ ^dev@([0-9a-f]{40})$ ]]; then
    [[ "${head}" == "${BASH_REMATCH[1]}" ]] || die "the checkout ${repo} is at ${head:0:7}, not at ${BASH_REMATCH[1]:0:7}; nothing was changed"
    name="runyard-dev-${head}-x86_64-unknown-linux-musl"
    what="development build ${head:0:7}"
  else
    die "${prebuilt}/tag names neither a release (vX.Y.Z) nor a development build (dev@<commit>); nothing was changed"
  fi
  want="$(awk -v f="${name}.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "${prebuilt}/SHA256SUMS" 2>/dev/null || true)"
  [[ "${want}" =~ ^[0-9a-f]{64}$ ]] || die "SHA256SUMS lists no ${name}.tar.gz; nothing was changed"
  echo "${want}  ${prebuilt}/${name}.tar.gz" | sha256sum -c - >/dev/null 2>&1 \
    || die "SHA-256 of ${name}.tar.gz does not match SHA256SUMS; nothing was changed"
  tmp="$(mktemp -d /var/tmp/runyard-release.XXXXXXXX)"
  trap 'rm -rf "${tmp}"' EXIT
  tar -xzf "${prebuilt}/${name}.tar.gz" -C "${tmp}" --no-same-owner || die "cannot unpack ${name}.tar.gz; nothing was changed"
  [[ -f "${tmp}/${name}/runyard" ]] || die "${name}.tar.gz has no ${name}/runyard; nothing was changed"
  install -m 0755 "${tmp}/${name}/runyard" "${out}.new"
  got="$("${out}.new" --version 2>/dev/null || true)"
  if [[ "${tag}" == dev@* ]]; then
    # a version (a pre-release, 0.21.0-DEV, except on a release pull request's commit before
    # its tag), the checkout's commit, and "dev build"
    dev_re="^runyard [0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)? \(${head:0:7}, dev build\)$"
    [[ "${got}" =~ ${dev_re} ]] || { rm -f "${out}.new"; die "the program of ${tag} says '${got}', expected a development build of ${head:0:7}; nothing was changed"; }
  elif [[ "${got}" != "${expect}" ]]; then
    rm -f "${out}.new"
    die "the program of ${tag} says '${got}', expected '${expect}'; nothing was changed"
  fi
  mv -f "${out}.new" "${out}"
  echo "${digest}" > "${out_dir}/source.sha256"
  echo "${tag}" > "${out_dir}/release-tag"
  rm -rf "${prebuilt}"
  say "${what}: ${got}, checked against SHA256SUMS (nothing built)"
  echo "${out}"
  exit 0
fi

if [[ "${1:-}" != "--force" && -x "${out}" && "$(cat "${out_dir}/source.sha256" 2>/dev/null)" == "${digest}" ]] && "${out}" --version >/dev/null 2>&1; then
  say "already built from this source: $("${out}" --version)"
  echo "${out}"
  exit 0
fi

# A detached checkout (a release or a development build) is never built here: its program is
# delivered (--prebuilt).
if ! git_ symbolic-ref -q HEAD >/dev/null; then
  die "the checkout ${repo} is at a release or a development build ($(git_ describe --tags --always 2>/dev/null)) whose program was not delivered; run runyard sync (or runyard init --host <this host>) from your machine; nothing was changed"
fi
rm -f "${out_dir}/release-tag"

# A C linker: absent on a fresh Ubuntu Server (packages.txt brings build-essential later).
if ! command -v cc >/dev/null 2>&1; then
  say "installing a C compiler and linker for the build (gcc, libc6-dev)"
  DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 -o Acquire::Retries=5 install -y --no-install-recommends gcc libc6-dev >&2 \
    || { apt-get -o DPkg::Lock::Timeout=600 update >&2 && DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 install -y --no-install-recommends gcc libc6-dev >&2; } \
    || die "could not install gcc; nothing was changed"
fi

tmp="$(mktemp -d /var/tmp/runyard-build.XXXXXXXX)"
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
