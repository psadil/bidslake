#!/usr/bin/env bash
# Experiment 1b (psadil/bidslake#39): which ordered construction keeps DuckDB's
# per-file open overlap? Exp 1 showed the shipped one (parallel=false + a global
# row_number() rebased per file) reads strictly one file at a time.
#
# Usage: exp1b_ordered_variants.sh FILELIST PREFIX "LATENCIES_US" [REPS]
# Same inputs and env as exp1_shapes.sh. Default DuckDB settings throughout.
#
# Each variant also writes its rows to a table, and the script checks every variant's
# (fid, line, row index) set against the shipped construction's, so a variant that
# is fast because it numbers rows wrongly is reported as WRONG rather than as a win.
#
# Output: CSV on stdout: variant,latency_us,wall_s,peak_in_flight,opens,matches_shipped
set -euo pipefail

filelist=$1
prefix=$2
latencies=$3
reps=${4:-3}
duck=${DUCK:-/Users/psadil/.pixi/envs/duckdb-cli/bin/duckdb}
shim=${SHIM:?set SHIM to the built liblatency_shim.dylib}

files=$(sed "s/.*/'&'/" "$filelist" | paste -sd, -)
values=$(awk '{printf "%s(\047%s\047, %d)", (NR>1?", ":""), $0, NR}' "$filelist")
opts="delim='\t', header=false, auto_detect=false, \
columns={'c0':'VARCHAR','c1':'VARCHAR','c2':'VARCHAR'}, null_padding=true, \
strict_mode=false, ignore_errors=true, filename='__src'"

# One macro so a per-file branch stays short: a wide table declares hundreds of
# columns, and repeating that in every branch would make the statement megabytes long.
macro="CREATE MACRO rd(f) AS TABLE \
SELECT __src, c0, (row_number() OVER () - 1) AS rn FROM read_csv(f, $opts);"
union=$(sed "s/.*/SELECT * FROM rd('&')/" "$filelist" | paste -sd'|' - | sed 's/|/ UNION ALL /g')

variant_sql() {
  case $1 in
    shipped) echo "INSERT INTO t SELECT m.fid, raw.c0, \
(raw.__grn - MIN(raw.__grn) OVER (PARTITION BY raw.__src)) \
FROM (SELECT __src, c0, row_number() OVER () AS __grn FROM read_csv([$files], $opts, parallel=false)) AS raw \
JOIN (VALUES $values) AS m(abs, fid) ON raw.__src = m.abs;" ;;
    # The same window, but without parallel=false: is the read or the window the serializer?
    window_parallel_read) echo "INSERT INTO t SELECT m.fid, raw.c0, \
(raw.__grn - MIN(raw.__grn) OVER (PARTITION BY raw.__src)) \
FROM (SELECT __src, c0, row_number() OVER () AS __grn FROM read_csv([$files], $opts)) AS raw \
JOIN (VALUES $values) AS m(abs, fid) ON raw.__src = m.abs;" ;;
    # One sequential read per file, numbered by its own window, as the single-file
    # recording path does; UNION ALL lets the branches run side by side.
    union_per_file) echo "INSERT INTO t SELECT m.fid, raw.c0, raw.rn \
FROM ($union) AS raw JOIN (VALUES $values) AS m(abs, fid) ON raw.__src = m.abs;" ;;
    # Read with the parallel multi-file scan into a temp table, then number each file's
    # rows from the table's insertion order. CTAS keeps source order under the default
    # preserve_insertion_order, and the partitioned window orders by rowid, so files may
    # interleave without breaking the numbering.
    ctas_then_number) echo "CREATE TEMP TABLE raw AS SELECT __src, c0 FROM read_csv([$files], $opts); \
INSERT INTO t SELECT m.fid, r.c0, row_number() OVER (PARTITION BY r.__src ORDER BY r.rowid) - 1 \
FROM (SELECT rowid, __src, c0 FROM raw) AS r JOIN (VALUES $values) AS m(abs, fid) ON r.__src = m.abs; \
DROP TABLE raw;" ;;
    # The same in one statement, through a materialized CTE (no rowid, so the CTE's own
    # scan order numbers the rows).
    cte_materialized) echo "INSERT INTO t WITH raw AS MATERIALIZED (SELECT __src, c0 FROM read_csv([$files], $opts)) \
SELECT m.fid, r.c0, (r.__grn - MIN(r.__grn) OVER (PARTITION BY r.__src)) \
FROM (SELECT __src, c0, row_number() OVER () AS __grn FROM raw) AS r \
JOIN (VALUES $values) AS m(abs, fid) ON r.__src = m.abs;" ;;
  esac
}

run_one() { # variant latency -> prints "wall peak opens" and leaves rows in $db
  local variant=$1 lat=$2 db=$3
  local out
  out=$(printf '%s\nCREATE OR REPLACE TABLE t (fid INT, line VARCHAR, idx BIGINT);\n.timer on\n%s\n' \
    "$macro" "$(variant_sql "$variant")" |
    DYLD_INSERT_LIBRARIES="$shim" LATENCY_PREFIX="$prefix" LATENCY_OPEN_US="$lat" \
      "$duck" "$db" -no-agent 2>&1)
  if grep -q "Error" <<<"$out"; then
    echo "error in $variant: $(grep -m1 -A2 Error <<<"$out")" >&2
    exit 1
  fi
  echo "$(grep -o 'real [0-9.]*' <<<"$out" | awk '{t += $2} END {printf "%.3f", t}') \
$(grep -o 'peak_in_flight=[0-9]*' <<<"$out" | cut -d= -f2) \
$(grep -o 'opens=[0-9]*' <<<"$out" | cut -d= -f2)"
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Reference rows from the shipped construction, with no latency.
run_one shipped 0 "$work/ref.duckdb" >/dev/null

echo "variant,latency_us,wall_s,peak_in_flight,opens,matches_shipped"
for variant in ${VARIANTS:-shipped window_parallel_read union_per_file ctas_then_number cte_materialized}; do
  for lat in $latencies; do
    best="" peak="" opens=""
    for ((i = 0; i < reps; i++)); do
      rm -f "$work/v.duckdb"
      read -r wall p o <<<"$(run_one "$variant" "$lat" "$work/v.duckdb")"
      if [[ -z $best ]] || awk "BEGIN{exit !($wall < $best)}"; then
        best=$wall peak=$p opens=$o
      fi
    done
    diff_rows=$("$duck" "$work/v.duckdb" -no-agent -noheader -list -c \
      "ATTACH '$work/ref.duckdb' AS ref (READ_ONLY); \
       SELECT (SELECT count(*) FROM (SELECT * FROM t EXCEPT ALL SELECT * FROM ref.t)) \
            + (SELECT count(*) FROM (SELECT * FROM ref.t EXCEPT ALL SELECT * FROM t));")
    matches=$([[ $diff_rows == 0 ]] && echo yes || echo "WRONG($diff_rows rows differ)")
    echo "$variant,$lat,$best,$peak,$opens,$matches"
  done
done
