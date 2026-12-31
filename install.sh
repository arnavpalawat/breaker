#!/bin/sh
# Installs the breaker binary for this machine, verified against the release's checksums.txt.
#
#   curl -fsSL https://raw.githubusercontent.com/arnavpalawat/breaker/main/install.sh | sh
#
# Environment:
#   BREAKER_VERSION        version to install (X.Y.Z); default: the latest release
#   BREAKER_PREFIX         install directory; default: $HOME/.local/bin
#   BREAKER_DOWNLOAD_BASE  where release assets live (mirrors, tests); needs BREAKER_VERSION
#
# It writes only $BREAKER_PREFIX/breaker (breaker.exe on Windows) and touches nothing else:
# no shell profiles, no PATH changes, no sudo.
set -u

REPO=arnavpalawat/breaker

say() { printf 'breaker install: %s\n' "$*" >&2; }
die() { say "$*"; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

# fetch URL FILE: download URL into FILE ("-" for stdout).
fetch() {
  if have curl; then
    curl -fsSL --connect-timeout 10 -o "$2" "$1"
  elif have wget; then
    wget -q -T 30 -O "$2" "$1"
  else
    die "need curl or wget"
  fi
}

sha256() {
  if have sha256sum; then sha256sum <"$1"
  elif have shasum; then shasum -a 256 <"$1"
  else die "need sha256sum or shasum to verify the download"; fi
}

main() {
  u=$(uname -sm) || die "uname failed"
  case ${u##* } in arm64 | aarch64) arch=arm64 ;; x86_64 | amd64) arch=x86_64 ;; *) arch= ;; esac
  ext=
  case ${u% *} in
    Darwin) os=darwin ;;
    Linux) os=linux ;;
    MINGW* | MSYS* | CYGWIN* | Windows_NT) os=windows ext=.exe ;;
    *) os= ;;
  esac
  if [ -z "$os" ] || [ -z "$arch" ]; then
    die "no prebuilt breaker for $u; build from source with cargo"
  fi
  asset=breaker-$os-$arch$ext

  base=${BREAKER_DOWNLOAD_BASE:-https://github.com/$REPO/releases/download}
  base=${base%/}
  version=${BREAKER_VERSION:-}
  version=${version#v}
  if [ -z "$version" ]; then
    [ -z "${BREAKER_DOWNLOAD_BASE:-}" ] || die "set BREAKER_VERSION when using BREAKER_DOWNLOAD_BASE"
    latest=$(fetch "https://api.github.com/repos/$REPO/releases/latest" -) ||
      die "cannot reach GitHub to find the latest release (set BREAKER_VERSION to pick one)"
    version=$(printf '%s\n' "$latest" | sed -n 's/^ *"tag_name": *"v\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$version" ] || die "could not find the latest release's version"
  fi
  case $version in
    *[!0-9A-Za-z.-]* | *..* | .* | -* | '') die "invalid version '$version'" ;;
  esac

  prefix=${BREAKER_PREFIX:-${HOME:?HOME is not set}/.local/bin}
  tmp=$(mktemp -d 2>/dev/null || mktemp -d -t breaker) || die "mktemp failed"
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM

  say "installing breaker v$version ($os-$arch) into $prefix"
  fetch "$base/v$version/checksums.txt" "$tmp/checksums" ||
    die "cannot download checksums for v$version from $base"
  IFS= read -r first <"$tmp/checksums" || :
  [ "$first" = "version $version" ] || die "checksums.txt is not for v$version (got '$first')"
  want=
  while IFS= read -r line || [ -n "$line" ]; do
    case $line in *"  $asset") want=${line%%  *} ;; esac
  done <"$tmp/checksums"
  case $want in *[!0-9a-f]*) want= ;; esac
  [ ${#want} -eq 64 ] || die "checksums.txt has no valid entry for $asset"

  fetch "$base/v$version/$asset" "$tmp/$asset" || die "cannot download $base/v$version/$asset"
  got=$(sha256 "$tmp/$asset") || die "cannot hash the download"
  [ "${got%% *}" = "$want" ] || die "checksum mismatch for $asset; not installing it"

  mkdir -p "$prefix" || die "cannot create $prefix"
  dest=$prefix/breaker$ext
  # Copy next to the destination first, then rename, so a running breaker is never half-written.
  part=$prefix/.breaker$ext.$$
  if ! cp "$tmp/$asset" "$part" || ! chmod 755 "$part" || ! mv -f "$part" "$dest"; then
    rm -f "$part"
    die "cannot write $dest"
  fi
  say "installed $dest"
  case ":${PATH:-}:" in
    *":$prefix:"*) ;;
    *) say "$prefix is not on your PATH; add this to your shell profile:"
       # shellcheck disable=SC2016 # $PATH is meant literally
       printf '  export PATH="%s:$PATH"\n' "$prefix" >&2 ;;
  esac
}

main "$@"
