# Helpers for .github/workflows/release.yml, sourced by its steps (bash -e).
# They decide on npm's exit status (stderr may hold harmless warnings),
# retry transient registry errors, and fail loudly on anything else.
# Test: bash scripts/tests/test-release-npm.sh

PKG="${PKG:-wick-mcp}"
# npm errors worth retrying (rate limits, 5xx, network).
NPM_TRANSIENT_RE="${NPM_TRANSIENT_RE:-E429|E5[0-9][0-9]|ETIMEDOUT|ECONNRESET|ECONNREFUSED|EAI_AGAIN|ENOTFOUND|ERR_SOCKET_TIMEOUT}"
RETRY_SLEEP="${RETRY_SLEEP:-15}"

# Prints `npm view $PKG@$1 $2` (or of $PKG itself when $1 is empty; empty
# if it doesn't exist: npm says E404), retrying transient errors. Fails on
# any other error.
npm_view_field() {
  local version=$1 field=$2 out attempt spec="$PKG"
  [ -n "$version" ] && spec="$PKG@$version"
  for attempt in 1 2 3 4; do
    if out=$(npm view "$spec" "$field" 2>npm-view.err); then
      printf '%s' "$out"
      return 0
    fi
    if grep -q E404 npm-view.err; then return 0; fi
    if ! grep -qE "$NPM_TRANSIENT_RE" npm-view.err || [ "$attempt" -eq 4 ]; then
      echo "npm view $spec $field failed:" >&2; cat npm-view.err >&2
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

# Polls `npm view $PKG@$1 $2` until it is non-empty, then prints it.
# Until $3 seconds have passed (default 1200), E404, empty answers and
# transient errors all mean "not yet": npm processes a new publish
# asynchronously (minutes) and its CDN is eventually consistent, so even a
# field of a version that was just visible can briefly read as missing.
# Any other npm error fails at once.
wait_field() {
  local version=$1 field=$2 limit=${3:-1200} out why
  local start=$SECONDS deadline=$((SECONDS + limit))
  while :; do
    if out=$(npm view "$PKG@$version" "$field" 2>npm-view.err); then
      if [ -n "$out" ]; then printf '%s' "$out"; return 0; fi
      why="empty"
    elif grep -q E404 npm-view.err; then
      why="E404"
    elif grep -qE "$NPM_TRANSIENT_RE" npm-view.err; then
      why=$(grep -oE "$NPM_TRANSIENT_RE" npm-view.err | head -1)
    else
      echo "npm view $PKG@$version $field failed:" >&2; cat npm-view.err >&2
      return 1
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "$PKG@$version $field was not available on npm after ${limit}s (last: $why)" >&2
      return 1
    fi
    echo "waiting for $PKG@$version $field ($((SECONDS - start))s, last: $why)" >&2
    sleep "$RETRY_SLEEP"
  done
}

# Waits until $PKG@$1 is visible on npm, up to $2 seconds (default 1200).
wait_published() {
  wait_field "$1" version "${2:-1200}" > /dev/null
}

# True if $PKG@$1 was published and later unpublished: npm keeps it in
# `time` but not in `versions`, and never allows the number again. Errors
# count as "no" (the caller then just omits that explanation).
was_unpublished() {
  local version=$1 meta read
  # Two reads a minute apart must agree: a packument caught mid-processing
  # (or a stale CDN copy) can briefly show a new version in `time` only.
  for read in 1 2; do
    meta=$(npm view "$PKG" time versions --json 2>/dev/null) || return 1
    jq -e --arg v "$version" '(.time | has($v)) and ((.versions // []) | index($v) | not)' <<<"$meta" > /dev/null || return 1
    [ "$read" = 1 ] && sleep "${UNPUBLISH_RECHECK:-60}"
  done
  return 0
}

# Fails unless the checksums.json inside the published $PKG@$1 equals the
# local checksums.json at $2 (built from this release's assets): otherwise
# every install of that version fails its checksum check. $3 bounds the
# wait for its tarball URL to be readable (default 60s; callers have
# already seen the version).
verify_published() {
  local version=$1 local_sums=$2 tarball
  tarball=$(wait_field "$version" dist.tarball "${3:-60}") || return 1
  if ! curl -fsSL --retry 3 --retry-delay 5 -o published.tgz "$tarball"; then
    echo "could not download $tarball" >&2
    return 1
  fi
  if ! tar tzf published.tgz > published-files.txt 2>tar.err; then
    echo "the download of $tarball is not a valid package tarball:" >&2; cat tar.err >&2
    return 1
  fi
  if ! grep -qx package/checksums.json published-files.txt; then
    echo "$PKG@$version on npm has no checksums.json (published before the launcher pinned checksums); its binaries can't be verified against this release. Release a new version." >&2
    return 1
  fi
  tar xzOf published.tgz package/checksums.json > published-checksums.json
  if ! jq -e --slurpfile a "$local_sums" '.sha256 == $a[0].sha256' published-checksums.json > /dev/null; then
    echo "$PKG@$version on npm pins different binaries than this release has:" >&2
    echo "npm:" >&2;     jq .sha256 published-checksums.json >&2
    echo "release:" >&2; jq .sha256 "$local_sums" >&2
    return 1
  fi
  echo "$PKG@$version on npm matches this release's checksums."
}

# Prints the tags of the repo's published (non-draft) GitHub releases that
# aren't prereleases, one per line ($GH_REPO or the current repo). Fails if
# they can't be listed. Only shipped releases count: a tag whose run failed
# must not outrank the hotfix shipped instead.
released_tags() {
  gh release list --exclude-drafts --limit 200 --json tagName,isPrerelease \
    --jq '.[] | select(.isPrerelease | not) | .tagName'
}

# True if tag $1 is a final release (vX.Y.Z) at or above every vX.Y.Z tag
# in $2 (one per line). Anything else in $2 (prereleases, which sort -V
# puts after their final, or stray tags like "vnext") is ignored.
is_highest_release() {
  local tag=$1 tags=$2 re='^v[0-9]+\.[0-9]+\.[0-9]+$'
  [[ "$tag" =~ $re ]] || return 1
  [ "$(printf '%s\n%s\n' "$tags" "$tag" | grep -E "$re" | sort -V | tail -1)" = "$tag" ]
}
