#!/usr/bin/env bash
# Experiment 3b (psadil/bidslake#39): replay the batched SELECTs that one real S3 ingest sent
# (captured with BIDSLAKE_TRACE_SQL=1) in the DuckDB CLI with HTTP logging on, one statement
# at a time, to see which table group costs what and whether its requests overlap.
#
# Usage: exp3b_s3_replay.sh TRACE_STDERR "SETTINGS..." [REPS]
#   TRACE_STDERR  stderr of an ingest run with BIDSLAKE_TRACE_SQL=1
#   SETTINGS      space-separated variants; each is `label` or `label:SET,a=1;SET,b=2`
#                 (commas stand for spaces), e.g. "default async_off:SET,async_threads=0"
#   REPS          runs per statement and variant; the fastest is reported (default 3)
#
# Env: DUCK (DuckDB CLI binary; default the pixi env's, launched directly).
#      CATALOG (optional): the catalog the traced ingest wrote, attached read-only, for
#      statements that join catalog tables (keyed tables look up `file_registry`).
#
# Output: CSV: statement,table,files,variant,wall_s,requests,head,get,peak_in_flight,avg_ms,
#   head_avg_ms,get_avg_ms
#   peak_in_flight is the most HTTP requests whose [start, start + duration] intervals
#   overlap, from duckdb_logs_parsed('HTTP'): 1 means the files were read one at a time.
set -euo pipefail

trace=$1
variants=$2
reps=${3:-3}
duck=${DUCK:-/Users/psadil/.pixi/envs/duckdb-cli/bin/duckdb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

grep '^BIDSLAKE_TRACE_SQL' "$trace" >"$work/stmts.tsv"

echo "statement,table,files,variant,wall_s,requests,head,get,peak_in_flight,avg_ms,head_avg_ms,get_avg_ms"
n=0
while IFS=$'\t' read -r _ table select; do
  n=$((n + 1))
  # Each URL appears in the read_csv list and again in the VALUES join.
  files=$(($(grep -o "'s3://" <<<"$select" | wc -l) / 2))
  for variant in $variants; do
    vlabel=${variant%%:*}
    vset=""
    if [[ $variant == *:* ]]; then
      vset="${variant#*:};"
      vset=${vset//,/ }
    fi
    best="" row=""
    for ((i = 0; i < reps; i++)); do
      {
        echo "LOAD httpfs;"
        if [[ -n ${CATALOG:-} ]]; then
          echo "ATTACH '$CATALOG' AS cat (READ_ONLY); USE cat;"
        fi
        echo "CREATE SECRET anon (TYPE S3, PROVIDER config, KEY_ID '', SECRET '', REGION 'us-east-1', URL_STYLE 'path', USE_SSL true);"
        echo "${vset//;/;$'\n'}"
        echo "CALL enable_logging('HTTP', storage='memory');"
        echo ".timer on"
        echo "CREATE TEMP TABLE t AS $select;"
        echo ".timer off"
        echo ".mode csv"
        echo ".headers off"
        cat <<'SQL'
WITH r AS (
  SELECT request.type AS method, request.start_time AS s,
         request.start_time + to_milliseconds(request.duration_ms) AS e, request.duration_ms AS d
  FROM duckdb_logs_parsed('HTTP')),
ev AS (SELECT s AS t, 1 AS step FROM r UNION ALL SELECT e, -1 FROM r),
c AS (SELECT sum(step) OVER (ORDER BY t, step ROWS UNBOUNDED PRECEDING) AS live FROM ev)
SELECT 'REQ', (SELECT count(*) FROM r), (SELECT count(*) FROM r WHERE method = 'HEAD'),
       (SELECT count(*) FROM r WHERE method = 'GET'), (SELECT max(live) FROM c),
       (SELECT round(avg(d)) FROM r), (SELECT round(avg(d)) FROM r WHERE method = 'HEAD'),
       (SELECT round(avg(d)) FROM r WHERE method = 'GET');
SQL
      } >"$work/q.sql"
      text=$("$duck" <"$work/q.sql" 2>&1 || true)
      wall=$(grep -o 'real [0-9.]*' <<<"$text" | tail -1 | awk '{print $2}' || true)
      req=$(grep '^REQ,' <<<"$text" | cut -d, -f2- || true)
      if [[ -z $wall || -z $req || $text == *'"exception_type"'* ]]; then
        echo "statement $n ($table) / $vlabel failed:" >&2
        tail -5 <<<"$text" >&2
        exit 1
      fi
      if [[ -z $best ]] || awk -v a="$wall" -v b="$best" 'BEGIN { exit !(a < b) }'; then
        best=$wall
        row="$n,$table,$files,$vlabel,$wall,$req"
      fi
    done
    echo "$row"
  done
done <"$work/stmts.tsv"
