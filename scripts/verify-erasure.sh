#!/usr/bin/env bash
# Prove, against a LIVE local Nebula + the running Rust service, that the erasure endpoints
# really delete graph data:
#   DELETE /api/v1/companion-signal?user_address=0x...   (companion taste edges only)
#   DELETE /api/v1/users/{user_address}                  (vertex + every edge, both directions)
#
# Why: the console transport can report an nGQL error as TEXT inside an Ok result. Then the read sees
# no rows, the service answers 200 {"deleted":0} / 204 and deletes nothing. This script checks Nebula
# DIRECTLY after every call, so "200 but still there" is a loud FAIL.
#
# Usage (nothing is started for you; Nebula and the Rust service must already be running):
#   scripts/verify-erasure.sh [--force]          (local dev: everything below has a default)
# Env (all optional for local dev):
#   INTERNAL_API_KEY  default: the INTERNAL_API_KEY line of ./.env (read here, never printed); it must be the
#                     same value the running Rust service was started with
#   NEBULA_HOST       default 127.0.0.1 (the service itself defaults to "graphd", which only resolves in Docker)
#   NEBULA_PASSWORD   default "nebula" (the same dev default as the service and theragraph-nebula's init script)
#   NEBULA_PORT       default 9669      NEBULA_USER default root     (same names/defaults as the service)
#   RUST_URL          default http://localhost:8080 (the service's API_PORT default)
# --force: run even if the fake test vertices already have edges (they are deleted at the end anyway).
#
# Only two fake addresses are touched (0x...0d1e5e, 0x...0d1e5f) and one fake post; all are removed
# at the end and on any failure. The Nebula password is passed to nebula-console as an argument, exactly
# like the service does, so it is visible to `ps` while a statement runs. Secrets are never printed.

set -euo pipefail

FORCE=0
for a in "$@"; do
  case "$a" in
    --force) FORCE=1 ;;
    -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
    *) echo "unknown argument: $a (usage: $0 [--force])" >&2; exit 2 ;;
  esac
done

CONSOLE=${NEBULA_CONSOLE:-/usr/local/bin/nebula-console}
RUST_URL=${RUST_URL:-http://localhost:8080}
RUST_URL=${RUST_URL%/}
NEBULA_PORT=${NEBULA_PORT:-9669}
NEBULA_USER=${NEBULA_USER:-root}
NEBULA_HOST=${NEBULA_HOST:-127.0.0.1}
NEBULA_PASSWORD=${NEBULA_PASSWORD:-nebula}
# The key: environment first, else the repo's own .env (the file the running service reads in dev).
if [ -z "${INTERNAL_API_KEY:-}" ] && [ -f "$(dirname "$0")/../.env" ]; then
  INTERNAL_API_KEY=$(grep -E '^INTERNAL_API_KEY=' "$(dirname "$0")/../.env" | tail -1 | cut -d= -f2- | sed -e 's/^"//' -e 's/"$//' -e "s/^'//" -e "s/'$//")
fi
SPACE=theragraph

T=0x00000000000000000000000000000000000d1e5e      # test user
O=0x00000000000000000000000000000000000d1e5f      # second fake user
TV="user:$T"; OV="user:$O"; PV="post:erasure-verify-0d1e5e"

# ---------------------------------------------------------------- preflight
mask() { local v=$1; echo "${v:0:2}***"; }
missing=""
for v in INTERNAL_API_KEY NEBULA_HOST NEBULA_PASSWORD; do
  [ -n "${!v:-}" ] || missing="$missing $v"
done
if [ -n "$missing" ]; then
  echo "verify-erasure: missing env var(s):$missing" >&2
  echo "  run: INTERNAL_API_KEY=<service key> scripts/verify-erasure.sh   (or put INTERNAL_API_KEY=... in ./.env)" >&2
  echo "  (INTERNAL_API_KEY: the key the Rust service was started with, see scripts/restart-dev.sh)" >&2
  exit 2
fi
[ -x "$CONSOLE" ] || { echo "verify-erasure: $CONSOLE not found or not executable (set NEBULA_CONSOLE=/path)" >&2; exit 2; }
command -v curl >/dev/null || { echo "verify-erasure: curl not found" >&2; exit 2; }
echo "key=$(mask "$INTERNAL_API_KEY") nebula=$NEBULA_HOST:$NEBULA_PORT user=$NEBULA_USER password=$(mask "$NEBULA_PASSWORD") rust=$RUST_URL"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/verify-erasure.XXXXXX")
chmod 700 "$TMP"
printf 'x-api-key: %s\n' "$INTERNAL_API_KEY" > "$TMP/hdr"   # a header file keeps the key out of `ps`
chmod 600 "$TMP/hdr"

# ---------------------------------------------------------------- helpers
RESULTS=()      # "PASS|FAIL<TAB>label<TAB>statement"
FAILED=0
NG_OUT=""       # last console output
HTTP_CODE=""    # last HTTP status
HTTP_BODY=""    # last HTTP body

# ng "<nGQL>": run through the console, keep stdout+stderr in NG_OUT. A console error is a hard stop
# for seed/cleanup statements (an nGQL typo in THIS script must not look like a service bug).
ng_raw() {
  NG_OUT=$("$CONSOLE" -addr "$NEBULA_HOST" -port "$NEBULA_PORT" -u "$NEBULA_USER" -p "$NEBULA_PASSWORD" \
           -e "USE $SPACE; $1" 2>&1) || { NG_OUT="console exited non-zero: $NG_OUT"; return 1; }
  # the console prints nGQL errors as text, often with exit 0
  case "$NG_OUT" in *"[ERROR"*|*"Error:"*|*"rror (-"*) return 1 ;; esac
  return 0
}
ng() { ng_raw "$1" || { echo "NEBULA STATEMENT FAILED: $1" >&2; echo "$NG_OUT" >&2; return 1; }; }

# rows: number of result rows of the LAST statement in NG_OUT ("Got N rows" / "Empty set")
rows() {
  local n
  n=$(printf '%s\n' "$NG_OUT" | sed -n 's/^Got \([0-9][0-9]*\) rows.*/\1/p' | tail -n 1)
  if [ -n "$n" ]; then echo "$n"
  elif printf '%s' "$NG_OUT" | grep -q "Empty set"; then echo 0
  else echo "?"; fi
}

# q "<nGQL read>": run it and echo the row count ("?" if output unrecognised)
q() { ng "$1" >/dev/null || { echo "?"; return; }; rows; }

# record PASS|FAIL "label" "statement"
record() {
  RESULTS+=("$1	$2	$3")
  [ "$1" = PASS ] || FAILED=1
}

# check_rows "label" "<read stmt>" expected_count
check_rows() {
  local label=$1 stmt=$2 want=$3 got
  got=$(q "$stmt")
  if [ "$got" = "$want" ]; then
    record PASS "$label (rows=$got)" "$stmt"
  else
    record FAIL "$label (want rows=$want, got rows=$got)" "$stmt"
    echo "---- FAIL: $label ----" >&2
    echo "statement: $stmt" >&2
    echo "Nebula output:" >&2; printf '%s\n' "$NG_OUT" >&2
    LAST_FAIL_OUT=$NG_OUT
  fi
}

# http METHOD URL [with_key=1]: sets HTTP_CODE and HTTP_BODY
http() {
  local method=$1 url=$2 key=${3:-1}
  if [ "$key" = 1 ]; then
    HTTP_CODE=$(curl -sS -o "$TMP/body" -w '%{http_code}' --max-time 40 -X "$method" -H "@$TMP/hdr" "$url") || HTTP_CODE=000
  else
    HTTP_CODE=$(curl -sS -o "$TMP/body" -w '%{http_code}' --max-time 40 -X "$method" "$url") || HTTP_CODE=000
  fi
  HTTP_BODY=$(cat "$TMP/body" 2>/dev/null || true)
}

# check_http "label" "curl shown" expected_code
check_http() {
  local label=$1 shown=$2 want=$3
  if [ "$HTTP_CODE" = "$want" ]; then record PASS "$label (http $HTTP_CODE)" "$shown"
  else
    record FAIL "$label (want http $want, got $HTTP_CODE, body: $HTTP_BODY)" "$shown"
    echo "---- FAIL: $label: Rust answered $HTTP_CODE $HTTP_BODY ----" >&2
  fi
}

cleanup() {
  local rc=$?
  set +e
  if [ "${SEEDED:-0}" = 1 ] || [ "${PREFLIGHT_OK:-0}" = 1 ]; then
    if ng_raw "DELETE VERTEX \"$TV\", \"$OV\", \"$PV\" WITH EDGE;"; then
      echo "cleanup: deleted $TV, $OV, $PV (with edges)"
    else
      echo "cleanup FAILED, remove by hand in nebula-console:" >&2
      echo "  USE $SPACE; DELETE VERTEX \"$TV\", \"$OV\", \"$PV\" WITH EDGE;" >&2
      echo "$NG_OUT" >&2
    fi
  fi
  rm -rf "$TMP"
  exit "$rc"
}
trap cleanup EXIT

# ---------------------------------------------------------------- preflight (services)
http GET "$RUST_URL/health" 0
if [ "$HTTP_CODE" != 200 ]; then
  echo "verify-erasure: Rust service did not answer GET $RUST_URL/health with 200 (got $HTTP_CODE)." >&2
  echo "  Start it yourself (this script never starts anything), e.g. scripts/restart-dev.sh, or set RUST_URL." >&2
  exit 2
fi
if ! ng_raw "SHOW SPACES;" || ! printf '%s' "$NG_OUT" | grep -q "$SPACE"; then
  echo "verify-erasure: Nebula did not answer 'SHOW SPACES' with space '$SPACE' at $NEBULA_HOST:$NEBULA_PORT." >&2
  echo "  Start graphd yourself and check NEBULA_HOST/NEBULA_PORT/NEBULA_USER/NEBULA_PASSWORD. Console said:" >&2
  printf '%s\n' "$NG_OUT" | sed 's/^/    /' >&2
  exit 2
fi
echo "preflight ok: Rust /health 200, Nebula space '$SPACE' present"

# Existing data on the fake vertices? (vertex props, out-edges of both users)
n_vertex=$(q "FETCH PROP ON user \"$TV\", \"$OV\" YIELD id(vertex) AS v;")
n_out_t=$(q "GO FROM \"$TV\" OVER * YIELD dst(edge) AS d;")
n_out_o=$(q "GO FROM \"$OV\" OVER * YIELD dst(edge) AS d;")
if [ "$n_vertex" = "?" ] || [ "$n_out_t" = "?" ] || [ "$n_out_o" = "?" ]; then
  echo "verify-erasure: could not read the test vertices (statement error). Console said:" >&2
  printf '%s\n' "$NG_OUT" >&2
  exit 2
fi
if [ "$FORCE" != 1 ] && [ $((n_vertex + n_out_t + n_out_o)) -gt 0 ]; then
  echo "verify-erasure: the fake test vertices already exist (vertices=$n_vertex out-edges=$((n_out_t + n_out_o)))." >&2
  echo "  Left over from an earlier run? Re-run with --force (they are deleted at the end)." >&2
  exit 2
fi
PREFLIGHT_OK=1
[ "$FORCE" = 1 ] && ng "DELETE VERTEX \"$TV\", \"$OV\", \"$PV\" WITH EDGE;" >/dev/null

# ---------------------------------------------------------------- (2) seed
# Statement shapes copied from the writers' goldens (nql.rs): ensure-user INSERT VERTEX, UPSERT EDGE
# for style/genre preferences, INSERT EDGE IF NOT EXISTS for follows/likes. Edges are rank 0.
SEEDED=1
S_USER_T="INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES \"$TV\":(\"$T\", \"\", 0, 0, 0, 0);"
S_USER_O="INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES \"$OV\":(\"$O\", \"\", 0, 0, 0, 0);"
S_POST="INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES \"$PV\":(\"erasure-verify-0d1e5e\", \"\", \"\", 0, 0, \"\", \"\");"
S_STYLE1="UPSERT EDGE ON style_preference \"$TV\" -> \"style:chill\" SET source = \"companion\", confidence = 0.8, time_context = \"evening\", updated_at = now();"
S_STYLE2="UPSERT EDGE ON style_preference \"$TV\" -> \"style:night\" SET source = \"companion\", confidence = 0.6, time_context = \"evening\", updated_at = now();"
S_GCOMP="UPSERT EDGE ON genre_preference \"$TV\" -> \"genre:7\" SET source = \"companion\", confidence = 0.5, updated_at = now();"
S_GDECL="UPSERT EDGE ON genre_preference \"$TV\" -> \"genre:techno\" SET source = \"declared\", confidence = 1.0, updated_at = now();"
S_FOLLOWS="INSERT EDGE IF NOT EXISTS follows(event_id, followed_at, weight) VALUES \"$TV\" -> \"$OV\":(\"verify-erasure-1\", now(), 1.0);"
S_FOLLOWED="INSERT EDGE IF NOT EXISTS follows(event_id, followed_at, weight) VALUES \"$OV\" -> \"$TV\":(\"verify-erasure-2\", now(), 1.0);"
S_LIKES="INSERT EDGE IF NOT EXISTS likes(event_id, liked_at, reaction_type, weight) VALUES \"$TV\" -> \"$PV\":(\"verify-erasure-3\", now(), \"like\", 1.0);"
echo "seeding fake data ..."
for s in "$S_USER_T" "$S_USER_O" "$S_POST" "$S_STYLE1" "$S_STYLE2" "$S_GCOMP" "$S_GDECL" "$S_FOLLOWS" "$S_FOLLOWED" "$S_LIKES"; do
  ng "$s" >/dev/null || { echo "verify-erasure: seeding failed (see above); nothing was sent to the Rust service." >&2; exit 2; }
done

# read-back statements (also reused after each delete)
R_STYLE1="FETCH PROP ON style_preference \"$TV\" -> \"style:chill\"@0 YIELD properties(edge).source AS source;"
R_STYLE2="FETCH PROP ON style_preference \"$TV\" -> \"style:night\"@0 YIELD properties(edge).source AS source;"
R_GCOMP="FETCH PROP ON genre_preference \"$TV\" -> \"genre:7\"@0 YIELD properties(edge).source AS source;"
R_GDECL="FETCH PROP ON genre_preference \"$TV\" -> \"genre:techno\"@0 YIELD properties(edge).source AS source;"
R_FOLLOWS="FETCH PROP ON follows \"$TV\" -> \"$OV\"@0 YIELD properties(edge).event_id AS e;"
R_FOLLOWED="FETCH PROP ON follows \"$OV\" -> \"$TV\"@0 YIELD properties(edge).event_id AS e;"
R_LIKES="FETCH PROP ON likes \"$TV\" -> \"$PV\"@0 YIELD properties(edge).event_id AS e;"
R_VERTEX="FETCH PROP ON user \"$TV\" YIELD properties(vertex).id AS id;"
R_ALL_OUT="GO FROM \"$TV\" OVER * YIELD type(edge) AS t, dst(edge) AS d;"
R_ALL_IN="GO FROM \"$OV\" OVER follows YIELD src(edge) AS s, dst(edge) AS d;"

check_rows "seed: style_preference user->style:chill exists"      "$R_STYLE1" 1
check_rows "seed: style_preference user->style:night exists"      "$R_STYLE2" 1
check_rows "seed: genre_preference companion genre:7 exists"      "$R_GCOMP" 1
check_rows "seed: genre_preference declared genre:techno exists"  "$R_GDECL" 1
check_rows "seed: follows test->other exists"                     "$R_FOLLOWS" 1
check_rows "seed: follows other->test (incoming) exists"          "$R_FOLLOWED" 1
check_rows "seed: likes test->post exists"                        "$R_LIKES" 1
check_rows "seed: user vertex exists"                             "$R_VERTEX" 1
check_rows "seed: all out-edges of test user = 6"                 "$R_ALL_OUT" 6
if [ "$FAILED" = 1 ]; then
  echo "verify-erasure: the SEED is not readable back, so the nGQL of this script (or the schema) is wrong." >&2
  echo "  No endpoint was called. Nebula output above shows why." >&2
  PRINT_TABLE=1
fi

# ---------------------------------------------------------------- (6a) auth + validation (no data touched)
if [ "$FAILED" = 0 ]; then
  U_A="$RUST_URL/api/v1/companion-signal?user_address=$T"
  U_B="$RUST_URL/api/v1/users/$T"

  http DELETE "$U_A" 0
  check_http "companion-signal without x-api-key is rejected" "curl -X DELETE $U_A (no key)" 401
  http DELETE "$U_B" 0
  check_http "forget user without x-api-key is rejected" "curl -X DELETE $U_B (no key)" 401
  http DELETE "$RUST_URL/api/v1/companion-signal?user_address=0xnot-an-address"
  check_http "companion-signal with an invalid address is 400" "curl -X DELETE -H x-api-key .../companion-signal?user_address=0xnot-an-address" 400
  http DELETE "$RUST_URL/api/v1/users/0xnot-an-address"
  check_http "forget user with an invalid address is 400" "curl -X DELETE -H x-api-key .../users/0xnot-an-address" 400
  check_rows "rejected calls deleted nothing (6 out-edges)" "$R_ALL_OUT" 6

  # ------------------------------------------------------------ (3) step A: companion delete
  http DELETE "$U_A"
  check_http "STEP A companion-signal delete answers 200" "curl -X DELETE -H x-api-key $U_A" 200
  if [ "$HTTP_BODY" = '{"deleted":3}' ]; then
    record PASS "STEP A body is {\"deleted\":3}" "response body"
  else
    record FAIL "STEP A body: want {\"deleted\":3}, got $HTTP_BODY" "response body"
    echo "---- FAIL: STEP A body $HTTP_BODY ----" >&2
    case "$HTTP_BODY" in *'"deleted":0'*)
      echo "  deleted:0 while the seed exists = the read saw no rows (error text inside an Ok result?)" >&2 ;; esac
  fi
  A_RESP="HTTP $HTTP_CODE $HTTP_BODY"
  check_rows "STEP A style_preference chill is GONE"          "$R_STYLE1" 0
  check_rows "STEP A style_preference night is GONE"          "$R_STYLE2" 0
  check_rows "STEP A companion genre:7 is GONE"               "$R_GCOMP" 0
  check_rows "STEP A DECLARED genre:techno STILL exists"      "$R_GDECL" 1
  check_rows "STEP A follows test->other STILL exists"        "$R_FOLLOWS" 1
  check_rows "STEP A likes test->post STILL exists"           "$R_LIKES" 1
  check_rows "STEP A user vertex STILL exists"                "$R_VERTEX" 1

  # ------------------------------------------------------------ (4) step B: forget user
  http DELETE "$U_B"
  check_http "STEP B forget user answers 204" "curl -X DELETE -H x-api-key $U_B" 204
  B_RESP="HTTP $HTTP_CODE $HTTP_BODY"
  check_rows "STEP B user vertex is GONE"                     "$R_VERTEX" 0
  check_rows "STEP B declared genre:techno edge is GONE"      "$R_GDECL" 0
  check_rows "STEP B follows test->other is GONE"             "$R_FOLLOWS" 0
  check_rows "STEP B likes test->post is GONE"                "$R_LIKES" 0
  check_rows "STEP B no out-edge of the test user is left"    "$R_ALL_OUT" 0
  check_rows "STEP B INCOMING follows other->test is GONE"    "$R_FOLLOWED" 0
  check_rows "STEP B other user has no follows edge left"     "$R_ALL_IN" 0

  # ------------------------------------------------------------ (5) idempotency
  http DELETE "$U_B"
  check_http "forget user again (idempotent) answers 204" "curl -X DELETE -H x-api-key $U_B (2nd time)" 204
  http DELETE "$U_A"
  check_http "companion delete on a forgotten user answers 200" "curl -X DELETE -H x-api-key $U_A (after forget)" 200
  [ "$HTTP_BODY" = '{"deleted":0}' ] && record PASS "companion delete on a forgotten user is {\"deleted\":0}" "response body" \
    || record FAIL "companion delete on a forgotten user: want {\"deleted\":0}, got $HTTP_BODY" "response body"

  if [ "$FAILED" = 1 ]; then
    echo >&2
    echo "################################################################" >&2
    echo "# FAIL: an endpoint answered but Nebula still shows the data, or" >&2
    echo "# the answer was not what the contract says. If a statement shows" >&2
    echo "# 'want rows=0, got rows=N' next to a 200/204, the service reported" >&2
    echo "# success while deleting nothing (nGQL error inside an Ok string)." >&2
    echo "# Step A Rust answered: ${A_RESP:-n/a}" >&2
    echo "# Step B Rust answered: ${B_RESP:-n/a}" >&2
    echo "# Nebula output for the last failing read is printed above." >&2
    echo "# Check the service log (e.g. /tmp/theragraph-rust.log) for the executed statements." >&2
    echo "################################################################" >&2
  fi
fi

# ---------------------------------------------------------------- table
echo
echo "=============== verify-erasure results ==============="
i=0
while [ "$i" -lt "${#RESULTS[@]}" ]; do
  IFS=$'\t' read -r st label stmt <<<"${RESULTS[$i]}"
  printf '%-4s  %s\n        %s\n' "$st" "$label" "$stmt"
  i=$((i + 1))
done
echo "======================================================="
if [ "$FAILED" = 0 ]; then echo "RESULT: PASS (${#RESULTS[@]} assertions)"; else echo "RESULT: FAIL"; fi
exit "$FAILED"
