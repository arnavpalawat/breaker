#!/bin/sh
# breaker-launcher 1
# Runs the breaker binary pinned by ./checksums (format: see breaker's src/release.rs),
# downloading and verifying it once per version. Managed by breaker; do not edit.
set -u
die() { printf 'breaker launcher: %s\n' "$*" >&2; exit 1; }
case $0 in */*) d=${0%/*} ;; *) d=. ;; esac
sums=$d/checksums
first=
{ IFS= read -r first || :; } <"$sums" 2>/dev/null || die "cannot read $sums"
if [ "$first" = dev ]; then
  if [ -n "${BREAKER_BIN:-}" ]; then exec "$BREAKER_BIN" "$@"; fi
  set -f; IFS=:
  for p in $PATH; do
    c=${p:-.}/breaker
    if [ -f "$c" ] && [ -x "$c" ]; then
      m=; { IFS= read -r m; IFS= read -r m; } <"$c" 2>/dev/null
      if [ "$m" != "# breaker-launcher 1" ]; then exec "$c" "$@"; fi
    fi
  done
  die "this repo uses a dev build (checksums says dev): set BREAKER_BIN or put breaker on PATH"
fi
case $first in "version "?*) v=${first#version } ;; *) die "$sums: first line must be 'version X.Y.Z' or 'dev'" ;; esac
case $v in *[!0-9A-Za-z.-]* | *..* | .* | -*) die "$sums: bad version '$v'" ;; esac
u=$(uname -sm) || die "uname failed"
case ${u##* } in arm64 | aarch64) a=arm64 ;; x86_64 | amd64) a=x86_64 ;; *) a= ;; esac
x=
case ${u% *} in
  Darwin) o=darwin ;; Linux) o=linux ;;
  MINGW* | MSYS* | CYGWIN* | Windows_NT) o=windows x=.exe ;; *) o= ;;
esac
if [ -z "$o" ] || [ -z "$a" ]; then die "no breaker build for $u"; fi
f=breaker-$o-$a$x
h=
while IFS= read -r l || [ -n "$l" ]; do case $l in *"  $f") h=${l%%  *} ;; esac; done <"$sums"
case $h in *[!0-9a-f]*) h= ;; esac
[ ${#h} -eq 64 ] || die "$sums has no valid sha256 for $f"
c=${XDG_CACHE_HOME:-${HOME:?HOME is not set}/.cache}/breaker/$v/$h
b=$c/$f
if [ -x "$b" ]; then exec "$b" "$@"; fi
url=${BREAKER_DOWNLOAD_BASE:-https://github.com/arnavpalawat/breaker/releases/download}
url=${url%/}/v$v/$f
mkdir -p "$c" || die "cannot create $c"
t=$c/.$f.$$
trap 'rm -f "$t"' EXIT
trap 'exit 1' HUP INT TERM
printf 'breaker: downloading v%s for %s\n' "$v" "$o-$a" >&2
if command -v curl >/dev/null 2>&1; then
  curl -fsSL --connect-timeout 10 -o "$t" "$url" || die "download failed: $url"
elif command -v wget >/dev/null 2>&1; then
  wget -q -T 30 -O "$t" "$url" || die "download failed: $url"
else
  die "need curl or wget to download $url"
fi
if command -v sha256sum >/dev/null 2>&1; then s=$(sha256sum <"$t")
elif command -v shasum >/dev/null 2>&1; then s=$(shasum -a 256 <"$t")
else die "need sha256sum or shasum to verify $f"; fi
[ "${s%% *}" = "$h" ] || die "checksum mismatch for $url; refusing to run it"
if ! chmod +x "$t" || ! mv -f "$t" "$b"; then die "cannot install $b"; fi
trap - EXIT
exec "$b" "$@"
