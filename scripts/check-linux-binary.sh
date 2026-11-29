#!/bin/bash
# Fails unless the Linux wick binary at $1 runs on glibc $2 (default 2.31:
# Debian 11, Ubuntu 20.04 and newer) and links only libraries every glibc
# system has, plus libcronet.so (shipped beside it). A binary built on a
# newer glibc picks up newer symbol versions (log10f@GLIBC_2.43 made
# 0.13.x fail to start on Debian 12 and Ubuntu 24.04).
set -euo pipefail
bin=$1 max=${2:-2.31}
need=$(objdump -T "$bin" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
echo "highest glibc symbol version: $need (allowed: $max)"
if [ "$(printf '%s\n%s\n' "$need" "$max" | sort -V | tail -1)" != "$max" ]; then
  echo "$bin needs glibc $need, above $max; these symbols:" >&2
  objdump -T "$bin" | grep -F "GLIBC_$need" >&2 || true
  exit 1
fi
allowed='^(libcronet\.so|libgcc_s\.so\.1|libm\.so\.6|libc\.so\.6|ld-linux-x86-64\.so\.2|libpthread\.so\.0|libdl\.so\.2|librt\.so\.1)$'
bad=$(objdump -p "$bin" | awk '/NEEDED/ {print $2}' | grep -Ev "$allowed" || true)
if [ -n "$bad" ]; then
  echo "$bin links libraries not every Linux system has: $bad" >&2
  exit 1
fi
echo "$bin: ok"
