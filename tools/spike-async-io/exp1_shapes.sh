#!/usr/bin/env bash
# Experiment 1 (psadil/bidslake#39): does DuckDB overlap per-file open latency for the
# read shapes bidslake sends, and which setting controls it?
#
# Usage: exp1_shapes.sh FILELIST PREFIX "LATENCIES_US" [REPS]
#   FILELIST   one absolute TSV path per line; they must share one header shape
#              (the shapes below declare three VARCHAR columns, as the batched read
#              declares its header)
#   PREFIX     path prefix the shim delays (the fixture root)
#   LATENCIES  space-separated open delays in microseconds, e.g. "0 1000 10000"
#   REPS       repetitions per cell; the minimum is reported (default 3)
#
# Env: DUCK (DuckDB CLI binary; default the pixi env's, launched directly so
# DYLD_INSERT_LIBRARIES survives), SHIM (path to liblatency_shim.dylib).
#
# Output: CSV on stdout: shape,settings,latency_us,wall_s,peak_in_flight,opens
set -euo pipefail

filelist=$1
prefix=$2
latencies=$3
reps=${4:-3}
duck=${DUCK:-/Users/psadil/.pixi/envs/duckdb-cli/bin/duckdb}
shim=${SHIM:?set SHIM to the built liblatency_shim.dylib}

files=$(sed "s/.*/'&'/" "$filelist" | paste -sd, -)
values=$(awk '{printf "%s(\047%s\047, %d)", (NR>1?", ":""), $0, NR}' "$filelist")

read_csv="read_csv([$files], delim='\t', header=false, auto_detect=false, \
columns={'c0':'VARCHAR','c1':'VARCHAR','c2':'VARCHAR'}, null_padding=true, \
strict_mode=false, ignore_errors=true, filename='__src'"

# The three shapes, mirroring `build_tabular_batch_select`:
#   count:     a bare multi-file scan, the upper bound on what the reader can overlap
#   unordered: INSERT ... SELECT ... FROM read_csv(...) JOIN (VALUES map), as for events
#   ordered:   the same with `parallel=false`, a global row_number() and the per-file
#              rebase, as for channels, confounds and every other ordered table
# bash 3.2 (macOS /bin/bash) has no associative arrays, hence a function.
shape_sql() {
  case $1 in
    count) echo "SELECT count(*) FROM $read_csv);" ;;
    unordered) echo "INSERT INTO t SELECT m.fid, raw.c0, raw.c1 FROM $read_csv) AS raw \
JOIN (VALUES $values) AS m(abs, fid) ON raw.__src = m.abs;" ;;
    ordered) echo "INSERT INTO t SELECT m.fid, raw.c0, \
(raw.__grn - MIN(raw.__grn) OVER (PARTITION BY raw.__src))::VARCHAR \
FROM (SELECT __src, c0, row_number() OVER () AS __grn FROM $read_csv, parallel=false)) AS raw \
JOIN (VALUES $values) AS m(abs, fid) ON raw.__src = m.abs;" ;;
  esac
}

settings_list=(
  "default|SELECT 1;"
  "async_threads=0|SET async_threads=0;"
  "read_ahead_depth=0|SET read_ahead_depth=0;"
  "async_threads=4|SET async_threads=4;"
  "async_threads=16|SET async_threads=16;"
  "threads=4|SET threads=4;"
  "threads=1|SET threads=1;"
)

echo "shape,settings,latency_us,wall_s,peak_in_flight,opens"
for shape in count unordered ordered; do
  for entry in "${settings_list[@]}"; do
    label=${entry%%|*}
    setting=${entry#*|}
    for lat in $latencies; do
      best=""
      peak=""
      opens=""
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
      echo "$shape,$label,$lat,$best,$peak,$opens"
    done
  done
done
