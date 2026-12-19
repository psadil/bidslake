#!/usr/bin/env bash
# Experiment 1d (psadil/bidslake#39): can DuckDB 2.0's async pool stand in for worker threads?
# Few worker threads (`threads`) with a large async pool (`async_threads`, up to its cap of
# 256), against the defaults, for the two read shapes main sends: the unordered batch (events)
# and the materialized ordered batch (channels, confounds, matrix files).
#
# Usage: exp1d_workers_vs_async.sh FILELIST PREFIX LATENCY_US [REPS]
#   FILELIST   one absolute TSV path per line
#   PREFIX     path prefix the shim delays
#   LATENCY_US open delay in microseconds
#   REPS       repetitions per cell; the fastest is reported (default 3)
#
# `SET threads` / `SET async_threads` resize the pools at runtime: a CLI process has 90
# threads by default here (18 workers + 72 async), 18 after `SET async_threads=0`, 274 after
# `SET async_threads=256`.
#
# Env: DUCK (DuckDB CLI, launched directly so DYLD_INSERT_LIBRARIES survives), SHIM.
# Output: CSV: shape,settings,wall_s,peak_in_flight,opens
set -euo pipefail

filelist=$1 prefix=$2 lat=$3 reps=${4:-3}
duck=${DUCK:-/Users/psadil/.pixi/envs/duckdb-cli/bin/duckdb}
shim=${SHIM:?set SHIM to the built liblatency_shim.dylib}

files=$(sed "s/.*/'&'/" "$filelist" | paste -sd, -)
values=$(awk '{printf "%s(\047%s\047, %d)", (NR>1?", ":""), $0, NR}' "$filelist")
opts="delim='\t', header=false, auto_detect=false, \
columns={'c0':'VARCHAR','c1':'VARCHAR','c2':'VARCHAR'}, null_padding=true, \
strict_mode=false, ignore_errors=true, filename='__src'"

shape_sql() {
  case $1 in
    unordered) echo "INSERT INTO t SELECT m.fid, raw.c0, raw.c1 FROM read_csv([$files], $opts) AS raw \
JOIN (VALUES $values) AS m(abs, fid) ON raw.__src = m.abs;" ;;
    ordered) echo "INSERT INTO t SELECT m.fid, raw.c0, \
((row_number() OVER (PARTITION BY raw.__src ORDER BY raw.__grn)) - 1)::VARCHAR \
FROM (WITH __read AS MATERIALIZED (SELECT __src, c0 FROM read_csv([$files], $opts)) \
SELECT __src, c0, row_number() OVER () AS __grn FROM __read) AS raw \
JOIN (VALUES $values) AS m(abs, fid) ON raw.__src = m.abs;" ;;
  esac
}

settings_list=(
  "threads=18 async=72 (defaults)|"
  "threads=18 async=256|SET async_threads=256;"
  "threads=4 async=72|SET threads=4;"
  "threads=4 async=256|SET threads=4; SET async_threads=256;"
  "threads=1 async=72|SET threads=1;"
  "threads=1 async=256|SET threads=1; SET async_threads=256;"
  "threads=1 async=0|SET threads=1; SET async_threads=0;"
)

echo "shape,settings,wall_s,peak_in_flight,opens"
for shape in unordered ordered; do
  for entry in "${settings_list[@]}"; do
    label=${entry%%|*} setting=${entry#*|}
    best="" peak="" opens=""
    for ((i = 0; i < reps; i++)); do
      out=$(printf 'CREATE TABLE t (fid INT, a VARCHAR, b VARCHAR);\n%s\n.timer on\n%s\n' \
        "$setting" "$(shape_sql "$shape")" |
        DYLD_INSERT_LIBRARIES="$shim" LATENCY_PREFIX="$prefix" LATENCY_OPEN_US="$lat" \
          "$duck" :memory: -no-agent 2>&1)
      if grep -q "Error" <<<"$out"; then
        echo "error in $shape/$label: $(grep -m1 Error <<<"$out")" >&2
        exit 1
      fi
      wall=$(grep -o 'real [0-9.]*' <<<"$out" | tail -1 | cut -d' ' -f2)
      if [[ -z $best ]] || awk "BEGIN{exit !($wall < $best)}"; then
        best=$wall
        peak=$(grep -o 'peak_in_flight=[0-9]*' <<<"$out" | cut -d= -f2)
        opens=$(grep -o 'opens=[0-9]*' <<<"$out" | cut -d= -f2)
      fi
    done
    echo "$shape,$label,$best,$peak,$opens"
  done
done
