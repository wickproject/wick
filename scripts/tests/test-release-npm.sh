#!/bin/bash
# Tests scripts/release-npm.sh with a stub `npm` that replays scripted
# responses, plus verify_published against the real published package when
# REAL=1 (needs network): bash scripts/tests/test-release-npm.sh
set -u
here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin"
# Each call to the stub consumes the next line of $work/responses:
# "<exit> <stdout> | <stderr>".
cat > "$work/bin/npm" <<'STUB'
#!/bin/bash
line=$(head -n1 "$RESP"); sed -i.bak 1d "$RESP"
code=${line%% *}; rest=${line#* }
out=${rest%%|*}; err=${rest#*|}
[ -n "${out// /}" ] && printf '%s\n' "${out% }"
[ -n "${err// /}" ] && printf '%s\n' "${err# }" >&2
exit "$code"
STUB
chmod +x "$work/bin/npm"
export PATH="$work/bin:$PATH" RESP="$work/responses" RETRY_SLEEP=0
cd "$work" || exit 1
# shellcheck source=/dev/null
. "$here/release-npm.sh"

fail=0
check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected [$2] got [$3]"; fail=1; fi
}
run() { # responses... ; then the command in $CMD
  printf '%s\n' "$@" > "$RESP"
  out=$(eval "$CMD" 2>/dev/null); rc=$?
}

CMD='npm_version_state 1.0.0'
run "0 1.0.0 | npm warn Unknown user config"; check "published despite stderr warning" "0 published" "$rc $out"
run "0  | npm warn something";               check "empty stdout is absent"           "0 absent" "$rc $out"
run "1  | npm error code E404";              check "E404 is absent"                   "0 absent" "$rc $out"
run "1  | npm error code E503" "0 1.0.0 | "; check "transient then published"         "0 published" "$rc $out"
run "1  | npm error code E401";              check "auth error fails"                 "1 " "$rc $out"
run "1  | E503" "1  | E503" "1  | E503" "1  | E503"; check "persistent transient fails" "1 " "$rc $out"

CMD='wait_published 1.0.0 5'
run "1  | E404" "1  | E404" "0 1.0.0 | "; check "waits through E404 until visible" "0 " "$rc $out"
run "1  | E401";                         check "wait stops on hard error"         "1 " "$rc $out"
run "1  | E503" "1  | E503" "1  | E503" "1  | E503" "1  | E503" "1  | E503" "0 1.0.0 | "
check "wait outlasts a long transient outage" "0 " "$rc $out"

CMD='wait_field 1.0.0 mcpName 5'
run "0 io.x/y | " ;                      check "field read when present"          "0 io.x/y" "$rc $out"
run "0  | " "1  | E404" "0 io.x/y | ";   check "empty or E404 field is retried"   "0 io.x/y" "$rc $out"
run "1  | E404" "1  | E404" "1  | E401"; check "hard error after E404s fails"     "1 " "$rc $out"
CMD='wait_field 1.0.0 mcpName 0'
run "0  | ";                             check "empty field until deadline fails" "1 " "$rc $out"

# Stub git: ls-remote prints $GIT_TAGS as refs, or fails if GIT_FAIL=1.
cat > "$work/bin/git" <<'STUB'
#!/bin/bash
[ "${GIT_FAIL:-}" = 1 ] && { echo "fatal: unable to access" >&2; exit 128; }
for t in $GIT_TAGS; do printf 'abc123\trefs/tags/%s\n' "$t"; done
STUB
chmod +x "$work/bin/git"
export GIT_TAGS GIT_FAIL=""
CMD='outranking_version v0.13.2'
GIT_TAGS="v0.12.0 v0.13.1 v0.14.0-rc1 vnext v2"
run '0 0.13.1 | ';                 check "next release outranked by nothing"     "0 " "$rc $out"
GIT_TAGS="v0.13.1 v0.14.0"
run '0 0.13.1 | ';                 check "a higher tag outranks"                 "0 v0.14.0" "$rc $out"
GIT_TAGS="v0.13.1"
run '0 0.14.0 | ';                 check "an untagged npm latest outranks"       "0 v0.14.0" "$rc $out"
run '0 0.14.0-rc1 | ';             check "a prerelease npm latest doesn't"       "0 " "$rc $out"
GIT_TAGS="v0.13.9"
CMD='outranking_version v0.13.10'
run '0 0.13.9 | ';                 check "v0.13.10 is above v0.13.9"             "0 " "$rc $out"
CMD='outranking_version v0.13.2'
GIT_TAGS=""
run '1  | npm error code E404';    check "first release (no package yet)"        "0 " "$rc $out"
run '1  | npm error code E401';    check "npm read failure fails"                "1 " "$rc $out"
GIT_FAIL=1
run '0 0.13.1 | ';                 check "git read failure fails"                "1 " "$rc $out"
GIT_FAIL=""
CMD='outranking_version v0.14.0'
GIT_TAGS="v0.14.0-rc1 v0.14.0"
run '0 0.13.1 | ';                 check "final is not outranked by its rc"      "0 " "$rc $out"
CMD='outranking_version vnext'
GIT_TAGS="" GIT_FAIL=1
run '0 untouched | ';              check "a non-version tag is always outranked" "0 vnext" "$rc $out"
check "...without reading npm or git" "0 untouched | " "$(cat "$RESP")"
GIT_FAIL=""

CMD='npm_dist_tag v0.14.0-rc1'
run;                               check "prerelease goes to next"               "0 next" "$rc $out"
GIT_TAGS="v0.13.1"
CMD='npm_dist_tag v0.13.2'
run '0 0.13.1 | ';                 check "highest goes to latest"                "0 latest" "$rc $out"
run '0 0.14.0 | ';                 check "outranked goes to legacy"              "0 legacy" "$rc $out"
CMD='npm_dist_tag v2'
run;                               check "non-version tag goes to legacy"        "0 legacy" "$rc $out"
CMD='npm_dist_tag v0.13.2'
run '1  | npm error code E401';    check "failed first check fails"              "1 " "$rc $out"
CMD='npm_dist_tag v0.13.2 legacy'
run '1  | npm error code E401';    check "failed re-check keeps legacy"          "0 legacy" "$rc $out"
CMD='npm_dist_tag v0.13.2 latest'
run '1  | npm error code E401';    check "failed re-check never keeps latest"    "1 " "$rc $out"
run '0 0.14.0 | ';                 check "re-check demotes latest to legacy"     "0 legacy" "$rc $out"
CMD='npm_dist_tag v0.13.2 legacy'
run '0 0.13.1 | ';                 check "re-check promotes legacy to latest"    "0 latest" "$rc $out"

CMD='npm_view_field "" dist-tags.latest'
run "0 0.13.1 | ";            check "package-level field"          "0 0.13.1" "$rc $out"
run "1  | npm error code E404"; check "package-level E404 is empty"  "0 " "$rc $out"
run "1  | npm error code E401"; check "package-level hard error fails" "1 " "$rc $out"

export UNPUBLISH_RECHECK=0
CMD='was_unpublished 1.0.0'
run '0 {"time":{"1.0.0":"t"},"versions":["0.9.0"]} | ' '0 {"time":{"1.0.0":"t"},"versions":["0.9.0"]} | '
check "unpublished on both reads" "0 " "$rc $out"
run '0 {"time":{"1.0.0":"t"},"versions":["0.9.0"]} | ' '0 {"time":{"1.0.0":"t"},"versions":["0.9.0","1.0.0"]} | '
check "mid-processing read is not unpublished" "1 " "$rc $out"
run '0 {"time":{"1.0.0":"t"},"versions":["0.9.0","1.0.0"]} | ';  check "published is not unpublished" "1 " "$rc $out"

# verify_published with a corrupt download reports it as such.
printf 'not a tarball' > bad.tgz
printf '%s\n' "0 file://$PWD/bad.tgz | " > "$RESP"; err=$(verify_published 1.0.0 /dev/null 0 2>&1 >/dev/null); rc=$?
check "corrupt tarball reported as invalid" "1 yes" "$rc $(grep -q 'not a valid package tarball' <<<"$err" && echo yes)"

if [ "${REAL:-0}" = 1 ]; then
  PATH=${PATH#"$work/bin:"}
  mkdir -p assets
  gh release download v0.13.1 -R wickproject/wick -p wick-darwin-arm64.tar.gz -p wick-linux-amd64.tar.gz -D assets
  node -e 'const fs=require("fs"),c=require("crypto");const s={};for(const f of fs.readdirSync("assets"))s[f]=c.createHash("sha256").update(fs.readFileSync("assets/"+f)).digest("hex");fs.writeFileSync("sums.json",JSON.stringify({version:"0.13.1",sha256:s}))'
  verify_published 0.13.1 sums.json >/dev/null 2>&1; check "real 0.13.1 matches its release" 0 $?
  jq '.sha256["wick-linux-amd64.tar.gz"]="00"' sums.json > bad.json
  verify_published 0.13.1 bad.json >/dev/null 2>&1; check "tampered sums mismatch" 1 $?
  verify_published 0.12.0 sums.json >/dev/null 2>&1; check "pre-checksums version fails clearly" 1 $?
fi
exit $fail
