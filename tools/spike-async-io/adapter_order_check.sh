#!/usr/bin/env bash
# The matrix and reader paths that bids-examples cannot reach (psadil/bidslake#39): index
# bidslake-synth FreeSurfer and FEAT trees with the shipped ordered read and with
# BIDSLAKE_SPIKE_ORDERED_READ=materialize, diff every table, and check that every file's
# row_idx in every ordered table starts at 0 and is contiguous.
#
# Usage: adapter_order_check.sh BINARY SYNTH_ROOT OUTDIR [REPS]
#   SYNTH_ROOT  output of `bidslake-synth --producer freesurfer --producer feat`
#   REPS        materialized runs per producer, each diffed against the shipped run (default 3)
set -euo pipefail

binary=$1
root=$2
out=$3
reps=${4:-3}
duck=${DUCK:-/Users/psadil/.pixi/envs/duckdb-cli/bin/duckdb}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"

index() { # producer, label, [ENV=VAL...]
  local producer=$1 label=$2
  shift 2
  local db="$out/$producer-$label.duckdb"
  rm -f "$db" "$db.wal"
  env "$@" "$binary" index --input "$root/$producer" --output "$db" --dataset-id "$producer" \
    --adapter freesurfer --adapter feat >/dev/null
  rm -rf "$out/$label/$producer"
  bash "$here/dump_catalog.sh" "$db" "$out/$label/$producer"
}

contiguity() { # catalog -> one line per ordered table: table rows files bad_files
  local db=$1
  local tables
  tables=$("$duck" -no-agent -readonly "$db" -noheader -list -c \
    "SELECT table_name FROM duckdb_columns() WHERE column_name = 'row_idx'
     INTERSECT SELECT table_name FROM duckdb_columns() WHERE column_name = 'file_id'
     INTERSECT SELECT table_name FROM duckdb_tables() WHERE estimated_size > 0 ORDER BY 1")
  for t in $tables; do
    "$duck" -no-agent -readonly "$db" -noheader -list -c "
      SELECT '$t', sum(n), count(*), count(*) FILTER (WHERE mn <> 0 OR mx <> n - 1 OR d <> n)
      FROM (SELECT file_id, min(row_idx) AS mn, max(row_idx) AS mx, count(*) AS n,
                   count(DISTINCT row_idx) AS d
            FROM \"$t\" GROUP BY file_id)"
  done
}

for producer in freesurfer feat; do
  index "$producer" shipped X_SPIKE_UNUSED=1
  for ((i = 1; i <= reps; i++)); do
    index "$producer" "mat$i" BIDSLAKE_SPIKE_ORDERED_READ=materialize
    if diff -rq "$out/shipped/$producer" "$out/mat$i/$producer" >/dev/null; then
      echo "$producer mat$i: identical to shipped ($(find "$out/shipped/$producer" -name '*.csv' | wc -l | tr -d ' ') tables)"
    else
      echo "$producer mat$i: DIFFERS from shipped:"
      diff -rq "$out/shipped/$producer" "$out/mat$i/$producer" | head -5
    fi
  done
  echo "$producer row_idx (table|rows|files|files with a gap or not starting at 0), materialized:"
  contiguity "$out/$producer-mat$reps.duckdb"
done
