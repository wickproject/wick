#!/bin/bash
# Usage: check-linux-binary.sh [--glibc-only] MAX_GLIBC FILE...
# Fails unless every FILE (the wick binary and the libcronet.so shipped
# beside it) loads on glibc MAX_GLIBC (2.31: Debian 11, Ubuntu 20.04 and
# newer) and links only libraries every glibc system has, plus the
# libcronet.so / libcef.so shipped beside it. A binary built on a newer glibc picks up newer symbol
# versions (log10f@GLIBC_2.43 made 0.13.x fail to start on Debian 12 and
# Ubuntu 24.04).
set -euo pipefail
# --glibc-only: check symbol versions but not the linked libraries (for
# libcef.so, whose system dependencies come from the distro).
glibc_only=
if [ "${1:-}" = --glibc-only ]; then glibc_only=1; shift; fi
if [ "$#" -lt 2 ] || ! [[ "$1" =~ ^[0-9]+\.[0-9]+$ ]]; then
  echo "usage: $0 [--glibc-only] MAX_GLIBC FILE..." >&2; exit 2
fi
max=$1; shift
command -v objdump >/dev/null || { echo "objdump not found (install binutils)" >&2; exit 1; }
allowed='^(libcronet\.so|libcef\.so|libgcc_s\.so\.1|libm\.so\.6|libc\.so\.6|ld-linux-x86-64\.so\.2|ld-linux-aarch64\.so\.1|libpthread\.so\.0|libdl\.so\.2|librt\.so\.1)$'
fail=0
for f in "$@"; do
  # Every GLIBC_* name the file requires: versioned symbols plus the
  # Version References section (which also lists non-numeric ones such as
  # GLIBC_ABI_DT_RELR, glibc 2.36+).
  names=$( { objdump -T "$f"; objdump -p "$f"; } | grep -o 'GLIBC_[A-Z0-9_.]*' | sort -u || true)
  if [ -z "$names" ]; then
    echo "$f: no GLIBC symbol versions found; is it a glibc-linked binary?" >&2
    fail=1; continue
  fi
  # GLIBC_PRIVATE ties a binary to the exact glibc it was built on.
  odd=$(grep -v '^GLIBC_[0-9][0-9.]*$' <<<"$names" || true)
  if [ -n "$odd" ]; then
    echo "$f requires non-numeric glibc versions: $odd (GLIBC_PRIVATE ties it to the exact glibc it was built on; GLIBC_ABI_DT_RELR needs glibc 2.36+)" >&2
    fail=1
  fi
  need=$(grep '^GLIBC_[0-9]' <<<"$names" | sed 's/^GLIBC_//' | sort -V | tail -1 || true)
  [ -n "$need" ] || { echo "$f: no numeric GLIBC version found" >&2; fail=1; continue; }
  echo "$f: highest glibc version required: $need (allowed: $max)"
  if [ "$(printf '%s\n%s\n' "$need" "$max" | sort -V | tail -1)" != "$max" ]; then
    echo "$f needs glibc $need, above $max:" >&2
    objdump -T "$f" | grep -F "GLIBC_$need" >&2 || true
    fail=1
  fi
  [ -n "$glibc_only" ] && continue
  bad=$(objdump -p "$f" | awk '/NEEDED/ {print $2}' | grep -Ev "$allowed" || true)
  if [ -n "$bad" ]; then
    echo "$f links libraries not every Linux system has: $bad" >&2
    fail=1
  fi
done
[ "$fail" = 0 ] && echo "ok: loads on glibc $max"
exit "$fail"
