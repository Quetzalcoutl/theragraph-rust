#!/usr/bin/env bash
# bench-feed.sh: time the Rust feed endpoints against seeded fake data, then remove it.
#
#   scripts/bench-feed.sh [--users N] [--posts N] [--likes N] [--follows N] [--runs N] [--keep] [--dry-run]
#
# Defaults: 200 users, 1500 posts, 40 likes per user, 12 follows per user, 6 timed runs per endpoint and sample user.
# The feed's candidates come from Postgres `nfts` (candidate_repository), personalised by graph edges, so BOTH are seeded:
#   Postgres  nfts rows under contract_address 0x00000000000000000000000000000000b3c0b3c0 (+ user_interactions likes);
#             one DELETE by that marker removes them (every foreign key cascades from nfts).
#   Nebula    users 0x00000000000000000000b3c0<16 hex>, post:<nft uuid> vertices, likes/follows/style edges.
# DEV data only: refuses a non-local Nebula host and any DATABASE_URL that is not localhost + a *_dev database.
# Cleanup runs at the end and on any failure (EXIT trap) unless --keep. Nothing here touches money or signing.
# Caches: only derived result caches are dropped (Redis rec:* keys and recommendation_cache rows of the zero address, which is
# what `trending` reads, and of the fake users), before timing and again at cleanup, so the numbers are computed not cached and no fake pool outlives the run.
# Skipped with a note when redis-cli is missing.
#
# Env (same names as verify-erasure.sh): INTERNAL_API_KEY and DATABASE_URL (else ./.env), PSQL (psql binary), NEBULA_HOST (127.0.0.1) NEBULA_PORT (9669)
# NEBULA_USER (root) NEBULA_PASSWORD (nebula), NEBULA_CONSOLE (/usr/local/bin/nebula-console),
# RUST_URL (http://127.0.0.1:8082; 127.0.0.1 not localhost, which may resolve to ::1).
#
# Reading the numbers: first run per endpoint is "cold" (caches empty), the rest are "warm". On a loaded laptop the
# absolute values are pessimistic and noisy: compare endpoints with each other, and one size with another, not with a budget.
set -uo pipefail

USERS=200 POSTS=1500 LIKES=40 FOLLOWS=12 RUNS=6 KEEP=0 DRY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --users) USERS=$2; shift 2 ;;
    --posts) POSTS=$2; shift 2 ;;
    --likes) LIKES=$2; shift 2 ;;
    --follows) FOLLOWS=$2; shift 2 ;;
    --runs) RUNS=$2; shift 2 ;;
    --keep) KEEP=1; shift ;;
    --dry-run) DRY=1; shift ;;
    -h|--help) sed -n '2,25p' "$0"; exit 0 ;;
    *) echo "bench-feed: unknown argument: $1" >&2; exit 2 ;;
  esac
done
for v in USERS POSTS LIKES FOLLOWS RUNS; do
  case "${!v}" in ''|*[!0-9]*) echo "bench-feed: --$(echo "$v" | tr 'A-Z' 'a-z') must be a whole number" >&2; exit 2 ;; esac
done
[ "$USERS" -ge 3 ] && [ "$POSTS" -ge 1 ] && [ "$RUNS" -ge 2 ] || { echo "bench-feed: need users>=3, posts>=1, runs>=2" >&2; exit 2; }

CONSOLE=${NEBULA_CONSOLE:-/usr/local/bin/nebula-console}
NEBULA_HOST=${NEBULA_HOST:-127.0.0.1}
NEBULA_PORT=${NEBULA_PORT:-9669}
NEBULA_USER=${NEBULA_USER:-root}
NEBULA_PASSWORD=${NEBULA_PASSWORD:-nebula}
RUST_URL=${RUST_URL:-http://127.0.0.1:8082}
RUST_URL=${RUST_URL%/}
SPACE=theragraph
BATCH=100
MARKER=0x00000000000000000000000000000000b3c0b3c0
# The indexer hides seed accounts from every people list by ONE list (theragraph-indexer priv/seed_markers.json). This script
# cannot read it, so it carries a byte-identical copy (scripts/seed-markers.json; the indexer's seed_markers_test.exs fails on
# drift) and refuses to seed an address the list does not hold: a user nobody told the indexer about would show up as a person.
BENCH_PREFIX=0x00000000000000000000b3c0
SEED_MARKERS="$(dirname "$0")/seed-markers.json"
for v in "$BENCH_PREFIX" "$MARKER"; do
  grep -q "\"value\": \"$v\"" "$SEED_MARKERS" 2>/dev/null || { echo "bench-feed: $v is not in $SEED_MARKERS; add it to theragraph-indexer priv/seed_markers.json first (and copy the file here)" >&2; exit 2; }
done
PSQL=${PSQL:-$(command -v psql || ls /usr/local/opt/postgresql/bin/psql /opt/homebrew/bin/psql 2>/dev/null | head -1)}
case "$NEBULA_HOST" in 127.0.0.1|localhost|::1) ;; *) echo "bench-feed: refusing NEBULA_HOST=$NEBULA_HOST (local dev Nebula only)" >&2; exit 2 ;; esac

if [ -z "${INTERNAL_API_KEY:-}" ] && [ -f "$(dirname "$0")/../.env" ]; then
  INTERNAL_API_KEY=$(grep -E '^INTERNAL_API_KEY=' "$(dirname "$0")/../.env" | tail -1 | cut -d= -f2- | sed -e 's/^"//' -e 's/"$//' -e "s/^'//" -e "s/'$//")
fi

if [ -z "${DATABASE_URL:-}" ] && [ -f "$(dirname "$0")/../.env" ]; then
  DATABASE_URL=$(grep -E '^DATABASE_URL=' "$(dirname "$0")/../.env" | tail -1 | cut -d= -f2- | sed -e 's/^"//' -e 's/"$//' -e "s/^'//" -e "s/'$//")
fi
TMP=$(mktemp -d "${TMPDIR:-/tmp}/bench-feed.XXXXXX")
chmod 700 "$TMP"
REDIS_URL=${REDIS_URL:-redis://localhost:6379/0}
purge_caches() {
  # Postgres feed cache (Redis -> recommendation_cache): Rust itself deletes these rows on every invalidation.
  "$PSQL" "$DATABASE_URL" -qAtc "DELETE FROM recommendation_cache WHERE user_address = '0x0000000000000000000000000000000000000000' OR user_address LIKE '0x00000000000000000000b3c0%'" >/dev/null 2>&1 || true
  command -v redis-cli >/dev/null || { echo "bench-feed: redis-cli not found; cached results may be served (numbers then show the cache)" >&2; return 0; }
  local pat
  for pat in 'rec:*:0x0000000000000000000000000000000000000000*' 'rec:*:0x00000000000000000000b3c0*'; do
    redis-cli -u "$REDIS_URL" --scan --pattern "$pat" 2>/dev/null | xargs -n 50 redis-cli -u "$REDIS_URL" DEL >/dev/null 2>&1 || true
  done
}
SEEDED=0 PG_SEEDED=0
cleanup() {
  local rc=$?
  if [ "$KEEP" = 1 ] && { [ "$SEEDED" = 1 ] || [ "$PG_SEEDED" = 1 ]; }; then
    echo "kept (--keep). Remove later: nebula-console -f $TMP/delete.ngql ; psql \"\$DATABASE_URL\" -c \"DELETE FROM nfts WHERE contract_address='$MARKER'\""; return
  fi
  local failed=0
  if [ "$SEEDED" = 1 ]; then
    echo "removing the fake graph ..."
    run_file "$TMP/delete.ngql" >/dev/null 2>"$TMP/delete.err" || { failed=1; echo "bench-feed: GRAPH CLEANUP FAILED. Remove by hand: nebula-console -f $TMP/delete.ngql" >&2; cat "$TMP/delete.err" >&2; }
  fi
  if [ "$PG_SEEDED" = 1 ]; then
    echo "removing the fake nfts ..."
    "$PSQL" "$DATABASE_URL" -v ON_ERROR_STOP=1 -qAtc "DELETE FROM nfts WHERE contract_address = '$MARKER'" >/dev/null 2>"$TMP/pgdel.err" || { failed=1; echo "bench-feed: POSTGRES CLEANUP FAILED. Run: DELETE FROM nfts WHERE contract_address = '$MARKER'" >&2; cat "$TMP/pgdel.err" >&2; }
  fi
  [ "$SEEDED" = 1 ] || [ "$PG_SEEDED" = 1 ] && purge_caches
  [ "$failed" = 0 ] && rm -rf "$TMP"
  return $rc
}
trap cleanup EXIT

# ---- statement generation (pure awk, deterministic) -------------------------------------------------
# addr i -> 0x00000000000000000000b3c0 + 16 hex; vertex ids "user:<addr>" / "post:benchfeed-<i>".
AWK_ADDR='function addr(i) { return sprintf("0x00000000000000000000b3c0%016x", i) }'
gen_inserts() {
  awk -v U="$USERS" -v P="$POSTS" -v L="$LIKES" -v F="$FOLLOWS" -v B="$BATCH" -v UF="$TMP/uuids" "$AWK_ADDR"'
  function flush(head, buf, n) { if (n > 0) print head buf ";" }
  BEGIN {
    for (i = 0; (getline line < UF) > 0; i++) id[i] = line
    if (i < P) { print "uuid list has " i " ids, need " P > "/dev/stderr"; exit 1 }
    print "USE '"$SPACE"';"
    # users
    head = "INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES "
    buf = ""; n = 0
    for (i = 0; i < U; i++) {
      a = addr(i); buf = buf (n ? ", " : "") sprintf("\"user:%s\":(\"%s\", \"bench%d\", %d, %d, %d, %d)", a, a, i, F, F, L, int(P / U))
      if (++n == B) { flush(head, buf, n); buf = ""; n = 0 }
    }
    flush(head, buf, n)
    # posts
    head = "INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES "
    buf = ""; n = 0
    for (p = 0; p < P; p++) {
      likes = (p * 7919) % 500; views = likes * 6 + (p % 37)
      buf = buf (n ? ", " : "") sprintf("\"post:%s\":(\"%s\", \"bench post %d\", \"%s\", %d, %d, \"bench,perf\", \"image\")", id[p], id[p], p, addr(p % U), views, likes)
      if (++n == B) { flush(head, buf, n); buf = ""; n = 0 }
    }
    flush(head, buf, n)
    # likes: user u likes posts spread across the catalogue
    head = "INSERT EDGE IF NOT EXISTS likes(event_id, liked_at, reaction_type, weight) VALUES "
    buf = ""; n = 0
    for (u = 0; u < U; u++) for (k = 0; k < L; k++) {
      p = (u * 131 + k * 977) % P
      buf = buf (n ? ", " : "") sprintf("\"user:%s\" -> \"post:%s\":(\"benchfeed-like-%d-%d\", now(), \"like\", 1.0)", addr(u), id[p], u, k)
      if (++n == B) { flush(head, buf, n); buf = ""; n = 0 }
    }
    flush(head, buf, n)
    # follows
    head = "INSERT EDGE IF NOT EXISTS follows(event_id, followed_at, weight) VALUES "
    buf = ""; n = 0
    for (u = 0; u < U; u++) for (k = 0; k < F; k++) {
      v = (u + k * 7 + 1) % U; if (v == u) v = (v + 1) % U
      buf = buf (n ? ", " : "") sprintf("\"user:%s\" -> \"user:%s\":(\"benchfeed-follow-%d-%d\", now(), 1.0)", addr(u), addr(v), u, k)
      if (++n == B) { flush(head, buf, n); buf = ""; n = 0 }
    }
    flush(head, buf, n)
    # taste: two style edges per user, so personalised ranking has something to read
    head = "INSERT EDGE IF NOT EXISTS style_preference(source, confidence, time_context, updated_at) VALUES "
    buf = ""; n = 0
    for (u = 0; u < U; u++) for (k = 0; k < 2; k++) {
      buf = buf (n ? ", " : "") sprintf("\"user:%s\" -> \"style:%s\":(\"companion\", 0.7, \"evening\", now())", addr(u), (k == 0 ? "chill" : "night"))
      if (++n == B) { flush(head, buf, n); buf = ""; n = 0 }
    }
    flush(head, buf, n)
  }'
}
gen_deletes() {
  awk -v U="$USERS" -v P="$POSTS" -v B="$BATCH" -v UF="$TMP/uuids" "$AWK_ADDR"'
  BEGIN {
    for (i = 0; (getline line < UF) > 0; i++) id[i] = line
    print "USE '"$SPACE"';"
    buf = ""; n = 0
    for (i = 0; i < U; i++) { buf = buf (n ? ", " : "") sprintf("\"user:%s\"", addr(i)); if (++n == B) { print "DELETE VERTEX " buf " WITH EDGE;"; buf = ""; n = 0 } }
    if (n) print "DELETE VERTEX " buf " WITH EDGE;"
    buf = ""; n = 0
    for (p = 0; p < P; p++) { buf = buf (n ? ", " : "") sprintf("\"post:%s\"", id[p]); if (++n == B) { print "DELETE VERTEX " buf " WITH EDGE;"; buf = ""; n = 0 } }
    if (n) print "DELETE VERTEX " buf " WITH EDGE;"
  }'
}

# The nft ids: Postgres derives them (md5 of "benchfeed-<i>" as a uuid) and they are read back after seeding. A dry run
# has no database, so it uses stand-in ids of the same shape.
if [ "$DRY" = 1 ]; then
  awk -v P="$POSTS" 'BEGIN { for (i = 0; i < P; i++) printf "00000000-0000-4000-8000-%012d\n", i }' > "$TMP/uuids"
  gen_inserts > "$TMP/insert.ngql"; gen_deletes > "$TMP/delete.ngql"
  echo "plan: $USERS users, $POSTS nfts, $((USERS * LIKES)) likes, $((USERS * FOLLOWS)) follows, $((USERS * 2)) taste edges ($(($(wc -l < "$TMP/insert.ngql") - 1)) graph insert statements, $(($(wc -l < "$TMP/delete.ngql") - 1)) delete statements)"
  echo "dry run: nothing sent. Files kept in $TMP"; trap - EXIT; exit 0
fi
echo "plan: $USERS users, $POSTS nfts, $((USERS * LIKES)) likes, $((USERS * FOLLOWS)) follows, $((USERS * 2)) taste edges"

# ---- preflight --------------------------------------------------------------------------------------
[ -n "${INTERNAL_API_KEY:-}" ] || { echo "bench-feed: INTERNAL_API_KEY missing (env or ./.env)" >&2; exit 2; }
[ -x "$CONSOLE" ] || { echo "bench-feed: $CONSOLE not found (set NEBULA_CONSOLE)" >&2; exit 2; }
[ -n "$PSQL" ] && [ -x "$PSQL" ] || { echo "bench-feed: psql not found (set PSQL=/path/to/psql)" >&2; exit 2; }
[ -n "${DATABASE_URL:-}" ] || { echo "bench-feed: DATABASE_URL missing (env or ./.env)" >&2; exit 2; }
case "$DATABASE_URL" in
  *@localhost/*_dev|*@127.0.0.1/*_dev|*@localhost:*/*_dev|*@127.0.0.1:*/*_dev) ;;
  *) echo "bench-feed: refusing DATABASE_URL: only localhost + a *_dev database" >&2; exit 2 ;;
esac
printf 'x-api-key: %s\n' "$INTERNAL_API_KEY" > "$TMP/hdr"; chmod 600 "$TMP/hdr"   # keeps the key out of `ps`
code=$(curl -s -m 10 -o /dev/null -w '%{http_code}' "$RUST_URL/health") || code=000
[ "$code" = 200 ] || { echo "bench-feed: Rust service not answering at $RUST_URL (health=$code)" >&2; exit 2; }
left=$("$PSQL" "$DATABASE_URL" -qAtc "SELECT count(*) FROM nfts WHERE contract_address = '$MARKER'") || { echo "bench-feed: cannot reach Postgres" >&2; exit 2; }
[ "$left" = 0 ] || { echo "bench-feed: $left fake nfts from an earlier run are still there. Remove: DELETE FROM nfts WHERE contract_address = '$MARKER'" >&2; exit 2; }

# run_file FILE: console runs the file in one session; the console prints nGQL errors as text with exit 0.
run_file() {
  local out
  out=$("$CONSOLE" -addr "$NEBULA_HOST" -port "$NEBULA_PORT" -u "$NEBULA_USER" -p "$NEBULA_PASSWORD" -f "$1" 2>&1) || { echo "console exited non-zero: $out" >&2; return 1; }
  case "$out" in *"[ERROR"*|*"rror (-"*) echo "$out" | grep -E "ERROR|rror \(-" | head -3 >&2; return 1 ;; esac
  return 0
}

# ---- seed -------------------------------------------------------------------------------------------
echo "seeding Postgres nfts ..."
t0=$(date +%s)
PG_SEEDED=1   # from here a failed seed still gets cleaned
"$PSQL" "$DATABASE_URL" -v ON_ERROR_STOP=1 -q >/dev/null 2>"$TMP/pg.err" <<SQL || { echo "bench-feed: Postgres seeding failed; cleaning up" >&2; cat "$TMP/pg.err" >&2; exit 2; }
INSERT INTO nfts (id, token_id, contract_address, contract_type, creator_address, owner_address, token_uri, likes_count, buys_count, comments_count,
                  creation_time, inserted_at, updated_at, genres, name, genre, image, ai_weight)
SELECT md5('benchfeed-' || i)::uuid, i, '$MARKER', (ARRAY['snap','art'])[1 + i % 2],
       '0x00000000000000000000b3c0' || lpad(to_hex(i % $USERS), 16, '0'), '0x00000000000000000000b3c0' || lpad(to_hex(i % $USERS), 16, '0'),
       'bench://' || i, (i * 7919) % 500, (i * 31) % 20, (i * 17) % 40,
       (now() - ((i % 25) || ' days')::interval - ((i % 24) || ' hours')::interval)::timestamp(0), now()::timestamp(0), now()::timestamp(0),
       ARRAY[(ARRAY['techno','chill','house','lofi'])[1 + i % 4]]::varchar[], 'bench ' || i, (ARRAY['techno','chill','house','lofi'])[1 + i % 4], 'bench.png', 1.0
FROM generate_series(0, $POSTS - 1) AS i;
INSERT INTO user_interactions (user_address, nft_id, interaction_type, nft_contract_type, nft_creator_address, source, event_id)
SELECT '0x00000000000000000000b3c0' || lpad(to_hex(u), 16, '0'), n.id, 'like', n.contract_type, lower(n.creator_address), 'benchfeed', 'benchfeed-like-' || u || '-' || k
FROM generate_series(0, $USERS - 1) AS u CROSS JOIN generate_series(0, $LIKES - 1) AS k
JOIN nfts n ON n.id = md5('benchfeed-' || ((u * 131 + k * 977) % $POSTS))::uuid
ON CONFLICT DO NOTHING;
SQL
"$PSQL" "$DATABASE_URL" -qAtc "SELECT id FROM nfts WHERE contract_address = '$MARKER' ORDER BY token_id" > "$TMP/uuids" || exit 2
[ "$(wc -l < "$TMP/uuids" | tr -d ' ')" = "$POSTS" ] || { echo "bench-feed: expected $POSTS seeded nfts, found $(wc -l < "$TMP/uuids")" >&2; exit 2; }
echo "postgres seeded in $(( $(date +%s) - t0 ))s"

gen_inserts > "$TMP/insert.ngql" || exit 2
gen_deletes > "$TMP/delete.ngql" || exit 2
echo "seeding the graph ($(($(wc -l < "$TMP/insert.ngql") - 1)) statements) ..."
SEEDED=1
t0=$(date +%s)
run_file "$TMP/insert.ngql" || { echo "bench-feed: graph seeding failed (see above); cleaning up" >&2; exit 2; }
echo "graph seeded in $(( $(date +%s) - t0 ))s"
# Nebula needs a moment before a fresh vertex is visible to every storaged.
sleep 3
purge_caches

# ---- time -------------------------------------------------------------------------------------------
S1=$(awk "$AWK_ADDR"' BEGIN { print addr(0) }')
S2=$(awk -v U="$USERS" "$AWK_ADDR"' BEGIN { print addr(int(U / 2)) }')
S3=$(awk -v U="$USERS" "$AWK_ADDR"' BEGIN { print addr(U - 1) }')
printf '\n%-44s %5s %8s %8s %8s %8s %9s\n' endpoint code cold_ms min_ms med_ms max_ms bytes
bench() {  # bench LABEL PATH
  local label=$1 path=$2 i code bytes secs list="" first=""
  for i in $(seq 1 "$RUNS"); do
    read -r code secs bytes < <(curl -s -m 60 -o /dev/null -H "@$TMP/hdr" -w '%{http_code} %{time_total} %{size_download}\n' "$RUST_URL$path" || echo "000 60 0")
    ms=$(awk -v s="$secs" 'BEGIN { printf "%d", s * 1000 }')
    [ -z "$first" ] && first=$ms || list="$list$ms\n"
  done
  printf "$list" | sort -n | awk -v l="$label" -v c="$code" -v f="$first" -v b="$bytes" \
    '{ v[NR] = $1 } END { printf "%-44s %5s %8d %8d %8d %8d %9d\n", l, c, f, v[1], v[int((NR + 1) / 2)], v[NR], b }'
}
bench "GET trending" "/api/v1/trending"
for pair in "u0:$S1" "u$((USERS / 2)):$S2" "u$((USERS - 1)):$S3"; do
  tag=${pair%%:*}; a=${pair#*:}
  bench "GET feed/$tag" "/api/v1/feed/$a"
  bench "GET enhanced-feed/$tag" "/api/v1/enhanced-feed/$a"
  bench "GET recommendations/$tag" "/api/v1/recommendations/$a"
done
echo
echo "codes other than 200 mean the row measured an error path (401 = key, 404/503 = route or graph), not the feed."
