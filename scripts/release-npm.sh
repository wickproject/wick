# Helpers for .github/workflows/release.yml, sourced by its steps (bash -e).
# They decide on npm's exit status (stderr may hold harmless warnings),
# retry transient registry errors, and fail loudly on anything else.
# Test: bash scripts/tests/test-release-npm.sh

PKG="${PKG:-wick-mcp}"
# npm errors worth retrying (rate limits, 5xx, network).
NPM_TRANSIENT_RE="${NPM_TRANSIENT_RE:-E429|E5[0-9][0-9]|ETIMEDOUT|ECONNRESET|ECONNREFUSED|EAI_AGAIN|ENOTFOUND|ERR_SOCKET_TIMEOUT}"
RETRY_SLEEP="${RETRY_SLEEP:-15}"

# Prints `npm view $PKG@$1 $2` (empty if the version doesn't exist: npm
# says E404), retrying transient errors. Fails on any other error.
npm_view_field() {
  local version=$1 field=$2 out attempt
  for attempt in 1 2 3 4; do
    if out=$(npm view "$PKG@$version" "$field" 2>npm-view.err); then
      printf '%s' "$out"
      return 0
    fi
    if grep -q E404 npm-view.err; then return 0; fi
    if ! grep -qE "$NPM_TRANSIENT_RE" npm-view.err || [ "$attempt" -eq 4 ]; then
      echo "npm view $PKG@$version $field failed:" >&2; cat npm-view.err >&2
      return 1
    fi
    echo "transient npm error (attempt $attempt), retrying:" >&2; cat npm-view.err >&2
    sleep "$RETRY_SLEEP"
  done
}

# Prints "published" or "absent" for $PKG@$1. "absent" also covers a
# version npm is still processing after a publish (minutes), which `npm
# view` can't see yet.
npm_version_state() {
  local out
  out=$(npm_view_field "$1" version) || return 1
  if [ -n "$out" ]; then echo published; else echo absent; fi
}

# Waits until $PKG@$1 is visible on npm (it can take several minutes to
# process a publish), up to $2 seconds (default 1200).
wait_published() {
  local version=$1 deadline=$((SECONDS + ${2:-1200})) state
  while :; do
    state=$(npm_version_state "$version") || return 1
    [ "$state" = published ] && return 0
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "$PKG@$version was not visible on npm after ${2:-1200}s" >&2
      return 1
    fi
    sleep "$RETRY_SLEEP"
  done
}

# Fails unless the checksums.json inside the published $PKG@$1 equals the
# local checksums.json at $2 (built from this release's assets): otherwise
# every install of that version fails its checksum check.
verify_published() {
  local version=$1 local_sums=$2 tarball
  tarball=$(npm_view_field "$version" dist.tarball) || return 1
  if [ -z "$tarball" ]; then
    echo "$PKG@$version is not on npm (yet)" >&2
    return 1
  fi
  if ! curl -fsSL --retry 3 --retry-delay 5 -o published.tgz "$tarball"; then
    echo "could not download $tarball" >&2
    return 1
  fi
  if ! tar xzOf published.tgz package/checksums.json > published-checksums.json 2>/dev/null; then
    echo "$PKG@$version on npm has no checksums.json (published before the launcher pinned checksums); its binaries can't be verified against this release. Release a new version." >&2
    return 1
  fi
  if ! jq -e --slurpfile a "$local_sums" '.sha256 == $a[0].sha256' published-checksums.json > /dev/null; then
    echo "$PKG@$version on npm pins different binaries than this release has:" >&2
    echo "npm:" >&2;     jq .sha256 published-checksums.json >&2
    echo "release:" >&2; jq .sha256 "$local_sums" >&2
    return 1
  fi
  echo "$PKG@$version on npm matches this release's checksums."
}
