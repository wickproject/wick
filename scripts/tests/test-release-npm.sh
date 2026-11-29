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

hr() { if is_highest_release "$1" "$2"; then echo yes; else echo no; fi; }
tags=$'v0.12.0\nv0.13.1\nv0.14.0-rc1\nv0.9.0'
check "next release is highest"            yes "$(hr v0.13.2 "$tags")"
check "backport is not highest"            no  "$(hr v0.12.5 "$tags")"
check "version compare, not string compare" yes "$(hr v0.13.10 $'v0.13.9\nv0.13.1')"
check "final release beats its own rc"     yes "$(hr v0.14.0 "$tags")"
check "final release beats a higher rc"    yes "$(hr v0.13.2 $'v0.13.1\nv0.14.0-rc1')"
check "prerelease is never highest"        no  "$(hr v0.15.0-rc1 "$tags")"
check "re-run of the current highest"      yes "$(hr v0.13.1 "$tags")"
check "first release"                      yes "$(hr v0.1.0 "")"
check "stray non-version tags are ignored" yes "$(hr v0.13.2 $'v0.13.1\nvnext\nv2\nvtest')"
check "non-version tag is never highest"   no  "$(hr vnext "$tags")"
check "below npm latest is not highest"    no  "$(hr v0.13.2 $'v0.13.1\nv0.14.0')"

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
