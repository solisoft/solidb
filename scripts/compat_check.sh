#!/usr/bin/env bash
# Data written by earlier releases, opened by this build (card #1185).
#
#   scripts/compat_check.sh CURRENT_SOLIDB_BIN WORK_DIR [VERSION ...]
#
# For each release (default: every 3.x, whose directories are solistore's),
# its linux-amd64 binary writes a set of data through HTTP — documents of
# every JSON type, an edge collection, persistent, unique, hash, fulltext
# and geo indexes, a vector index, a columnar collection — and stops
# cleanly. The current binary then opens that directory and must read it
# whole: the same documents, every index consistent (`/check`), the
# fulltext, geo and vector searches answering, the columnar rows and sums.
# Exit 1 when a release's data does not read back.
#
# Needs curl, jq and gh (to download the releases).
set -uo pipefail

CURRENT=$1
WORK=$2
shift 2
VERSIONS=("$@")
[ ${#VERSIONS[@]} -eq 0 ] && VERSIONS=(v3.0.0 v3.1.2 v3.2.0 v3.3.0)
PASS=compat-pass-1
PORT=6931
URL=http://127.0.0.1:$PORT
mkdir -p "$WORK"
failed=0

start() { # binary, data dir; sets PID and TOKEN
  SOLIDB_ADMIN_PASSWORD=$PASS "$1" --host 127.0.0.1 --port $PORT --data-dir "$2" \
    --no-lua --dev >"$2.log" 2>&1 &
  PID=$!
  TOKEN=""
  for _ in $(seq 150); do
    TOKEN=$(curl -s -X POST $URL/auth/login -H 'Content-Type: application/json' \
      -d "{\"username\":\"admin\",\"password\":\"$PASS\"}" | jq -r '.token // empty' 2>/dev/null)
    [ -n "$TOKEN" ] && return 0
    sleep 0.2
  done
  echo "  the server did not answer; its log:"
  tail -n 20 "$2.log"
  return 1
}

stop() { # gracefully, as an upgrade does
  kill -TERM "$PID" 2>/dev/null
  for _ in $(seq 100); do kill -0 "$PID" 2>/dev/null || return 0; sleep 0.2; done
  kill -KILL "$PID" 2>/dev/null
  wait "$PID" 2>/dev/null
}

api() { # method, path, body
  curl -s -X "$1" "$URL$2" -H "Authorization: Bearer $TOKEN" \
    -H 'Content-Type: application/json' ${3:+-d "$3"}
}

q() { # query -> the result array
  api POST /_api/database/app/cursor "$(jq -nc --arg q "$1" '{query: $q, batchSize: 100000}')" |
    jq -c '.result'
}

write_data() {
  api POST /_api/database '{"name":"app"}' >/dev/null
  api POST /_api/database/app/collection '{"name":"people"}' >/dev/null
  api POST /_api/database/app/collection '{"name":"knows","type":"edge"}' >/dev/null
  api POST /_api/database/app/collection '{"name":"places"}' >/dev/null
  api POST /_api/database/app/collection '{"name":"emb"}' >/dev/null
  q "FOR i IN 0..299 INSERT {_key: CONCAT('p', i), email: CONCAT('u', i, '@x.org'), age: i % 70,
     name: i % 3 == 0 ? 'Zoë' : CONCAT('n', i), score: i / 7, neg: -i, big: 9007199254740993,
     ok: i % 2 == 0, none: null, tags: i % 2 == 0 ? ['a', 'b'] : [], bio: CONCAT('likes ', i % 4 == 0 ? 'rust' : 'tea'),
     addr: {city: i % 5 == 0 ? null : 'Lyon', zip: i}} INTO people" >/dev/null
  q "FOR i IN 0..199 INSERT {_from: CONCAT('people/p', i), _to: CONCAT('people/p', (i * 7) % 300), since: 2000 + i % 20} INTO knows" >/dev/null
  q "FOR i IN 0..49 INSERT {_key: CONCAT('g', i), loc: {lat: 45 + i / 100, lon: 4 + i / 100}} INTO places" >/dev/null
  q "FOR i IN 0..59 INSERT {_key: CONCAT('e', i), v: [i % 7, i % 5, i % 3, 1]} INTO emb" >/dev/null
  api POST /_api/database/app/index/people '{"name":"by_email","fields":["email"],"unique":true}' >/dev/null
  api POST /_api/database/app/index/people '{"name":"by_age","fields":["age","name"]}' >/dev/null
  api POST /_api/database/app/index/people '{"name":"by_name","fields":["name"],"type":"hash"}' >/dev/null
  api POST /_api/database/app/index/people '{"name":"ft_bio","fields":["bio"],"type":"fulltext"}' >/dev/null
  api POST /_api/database/app/index/knows '{"name":"by_since","fields":["since"]}' >/dev/null
  api POST /_api/database/app/geo/places '{"name":"geo_loc","field":"loc"}' >/dev/null
  api POST /_api/database/app/vector/emb '{"name":"emb_v","field":"v","dimension":4,"metric":"cosine"}' >/dev/null
  api POST /_api/database/app/columnar '{"name":"metrics","columns":[{"name":"host","type":"string"},{"name":"cpu","type":"float64","nullable":true},{"name":"n","type":"int64"}]}' >/dev/null
  rows=$(jq -nc '[range(0;300) | {host: "h\(. % 4)", cpu: (if . % 9 == 0 then null else . / 8 end), n: .}]')
  api POST /_api/database/app/columnar/metrics/insert "{\"rows\":$rows}" >/dev/null
  # Writes after the indexes, so they hold entries made by both paths.
  q "FOR p IN people FILTER p.age == 3 UPDATE p WITH {age: 71, name: 'moved'} IN people" >/dev/null
  q "FOR p IN people FILTER p.age == 4 REMOVE p IN people" >/dev/null
}

# What the data reads as: compared between the release and this build.
read_data() {
  echo "people $(q 'FOR p IN people SORT p._key RETURN UNSET(p, "_rev")' | sha256sum | cut -c1-16)"
  echo "count $(q 'RETURN COLLECTION_COUNT("people")')"
  echo "knows $(q 'FOR e IN knows SORT e._from, e._to, e.since RETURN [e._from, e._to, e.since]' | sha256sum | cut -c1-16)"
  echo "by_email $(q 'FOR p IN people FILTER p.email == "u42@x.org" RETURN p._key')"
  echo "by_age $(q 'FOR p IN people FILTER p.age == 71 SORT p._key RETURN p._key' | sha256sum | cut -c1-16)"
  echo "by_name $(q 'FOR p IN people FILTER p.name == "Zoë" COLLECT WITH COUNT INTO n RETURN n')"
  echo "fulltext $(q 'FOR p IN FULLTEXT(people, "bio", "rust") SORT p._key RETURN p._key' | sha256sum | cut -c1-16)"
  echo "geo $(q 'FOR g IN NEAR("places", {lat: 45, lon: 4}, 5000, "loc") RETURN g._key')"
  echo "vector $(api POST /_api/database/app/vector/emb/emb_v/search '{"vector":[3,2,1,1],"limit":3}' | jq -c '[.results[].doc_key]')"
  echo "columnar $(q 'FOR m IN metrics COLLECT h = m.host AGGREGATE s = SUM(m.cpu), c = COUNT(m.n) SORT h RETURN [h, s, c]')"
}

checks() {
  for c in people knows; do
    echo "check $c $(api POST /_api/database/app/index/$c/check | jq -c '.consistent')"
  done
}

for v in "${VERSIONS[@]}"; do
  echo "== $v"
  dir="$WORK/$v"
  rm -rf "$dir" && mkdir -p "$dir/bin"
  if ! gh release download "$v" -p solidb-linux-amd64.tar.gz -D "$dir/bin" >/dev/null 2>&1; then
    echo "FAILED  $v: no linux-amd64 binary"
    failed=1
    continue
  fi
  tar -xzf "$dir/bin/solidb-linux-amd64.tar.gz" -C "$dir/bin"
  old=$(find "$dir/bin" -type f -name solidb | head -1)
  chmod +x "$old"
  start "$old" "$dir/data" || { failed=1; continue; }
  write_data
  read_data >"$dir/release.txt"
  stop
  start "$CURRENT" "$dir/data" || { echo "FAILED  $v: this build did not open it"; failed=1; continue; }
  read_data >"$dir/current.txt"
  checks >"$dir/checks.txt"
  stop
  if ! diff -u "$dir/release.txt" "$dir/current.txt"; then
    echo "FAILED  $v: the data reads differently"
    failed=1
  elif grep -qv ' true$' "$dir/checks.txt"; then
    echo "FAILED  $v: an index is not consistent"
    cat "$dir/checks.txt"
    failed=1
  elif grep -qE ' (null|\[\]|)$' "$dir/current.txt"; then
    echo "FAILED  $v: a read came back empty"
    cat "$dir/current.txt"
    failed=1
  else
    echo "ok      $v"
    cat "$dir/current.txt"
  fi
done
exit $failed
