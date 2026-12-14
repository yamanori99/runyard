#!/bin/sh
# Install runyard from a GitHub Release: the binary for this machine (Linux x86-64, statically
# linked; macOS on Apple silicon), checked against the release's SHA256SUMS before anything is
# installed. No Rust needed. Usage:
#   curl -fsSL https://raw.githubusercontent.com/yamanori99/runyard/main/install.sh | RUNYARD_REPO=yamanori99/runyard sh
# Settings (on the right of the pipe, for sh):
#   RUNYARD_REPO     <owner>/<repository> to install from (required)
#   RUNYARD_VERSION  vX.Y.Z (default: the latest release)
#   RUNYARD_BIN_DIR  where to put runyard (default: ~/.local/bin)
#   RUNYARD_VERIFY_PROVENANCE=0  skip the provenance check below (not recommended)
# The build provenance is verified too (gh attestation verify, so gh is needed): the archive was
# built by the release workflow of that repository, from the release's tag, on a runner GitHub
# hosts.
set -eu

say() { printf 'install: %s\n' "$*"; }
die() { printf 'install: error: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" > /dev/null 2>&1; }

repo="${RUNYARD_REPO:-}"
[ -n "${repo}" ] || die "set RUNYARD_REPO=<owner>/<repository> (on the right of the pipe: | RUNYARD_REPO=... sh)"
case "${repo}" in
  */*) ;;
  *) die "RUNYARD_REPO must be <owner>/<repository>, not '${repo}'" ;;
esac
have curl || die "curl is required"
have tar || die "tar is required"

case "$(uname -s)/$(uname -m)" in
  Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-musl ;;
  Darwin/arm64 | Darwin/aarch64) target=aarch64-apple-darwin ;;
  *) die "no release binary for $(uname -s) $(uname -m); build from source: cargo install --locked --git https://github.com/${repo} runyard" ;;
esac

base="${RUNYARD_DOWNLOAD_BASE:-https://github.com/${repo}/releases}"
tag="${RUNYARD_VERSION:-latest}"
if [ "${tag}" = latest ]; then
  # from the API: the redirect of .../releases/latest is cached and can lag behind a new release
  tag="$(curl -fsSL -H 'Accept: application/vnd.github+json' "https://api.github.com/repos/${repo}/releases/latest" \
    | sed -n 's/^ *"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
fi
case "${tag}" in
  v[0-9]*.[0-9]*.[0-9]*) ;;
  *) die "cannot tell the latest release of ${repo} (got '${tag}'); set RUNYARD_VERSION=vX.Y.Z" ;;
esac

name="runyard-${tag}-${target}"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT INT HUP TERM
say "downloading ${name}.tar.gz and SHA256SUMS of ${repo} ${tag}"
curl -fsSL --retry 3 -o "${tmp}/${name}.tar.gz" "${base}/download/${tag}/${name}.tar.gz" \
  || die "could not download ${base}/download/${tag}/${name}.tar.gz; nothing was installed"
curl -fsSL --retry 3 -o "${tmp}/SHA256SUMS" "${base}/download/${tag}/SHA256SUMS" \
  || die "could not download SHA256SUMS; nothing was installed"

want="$(awk -v f="${name}.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "${tmp}/SHA256SUMS")"
[ -n "${want}" ] || die "SHA256SUMS lists no ${name}.tar.gz; nothing was installed"
if have sha256sum; then
  got="$(sha256sum "${tmp}/${name}.tar.gz" | cut -d' ' -f1)"
else
  got="$(shasum -a 256 "${tmp}/${name}.tar.gz" | cut -d' ' -f1)"
fi
[ "${got}" = "${want}" ] || die "SHA-256 of ${name}.tar.gz is ${got}, SHA256SUMS says ${want}; nothing was installed"
say "SHA-256 matches SHA256SUMS"

if [ "${RUNYARD_VERIFY_PROVENANCE:-1}" = 0 ]; then
  say "build provenance NOT verified (RUNYARD_VERIFY_PROVENANCE=0): only the SHA-256 against the release's own SHA256SUMS was checked"
else
  have gh || die "gh is needed to verify the build provenance (https://cli.github.com); nothing was installed"
  gh attestation verify "${tmp}/${name}.tar.gz" --repo "${repo}" \
    --signer-workflow "${repo}/.github/workflows/release.yml" --source-ref "refs/tags/${tag}" \
    --deny-self-hosted-runners > /dev/null \
    || die "the build provenance of ${name}.tar.gz does not verify (built by ${repo}'s release.yml from ${tag}?); nothing was installed"
  say "build provenance verified (built by the release workflow of ${repo} from ${tag})"
fi

tar -xzf "${tmp}/${name}.tar.gz" -C "${tmp}"
bin="${tmp}/${name}/runyard"
[ -f "${bin}" ] || die "the archive has no ${name}/runyard; nothing was installed"
chmod 0755 "${bin}"
version="$("${bin}" --version)" || die "the downloaded runyard does not run here; nothing was installed"
case "${version}" in
  "runyard ${tag#v} "*) ;;
  *) die "the downloaded runyard says '${version}', not ${tag}; nothing was installed" ;;
esac

dir="${RUNYARD_BIN_DIR:-${HOME}/.local/bin}"
mkdir -p "${dir}"
# replaced in one rename, so a running runyard is never half-written
cp "${bin}" "${dir}/.runyard.new.$$"
mv -f "${dir}/.runyard.new.$$" "${dir}/runyard"
say "installed ${dir}/runyard (${version})"
case ":${PATH}:" in
  *":${dir}:"*) ;;
  *) say "${dir} is not on PATH; add it, for example: export PATH=\"${dir}:\$PATH\"" ;;
esac
