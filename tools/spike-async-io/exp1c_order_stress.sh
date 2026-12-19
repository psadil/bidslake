#!/usr/bin/env bash
# Experiment 1c (psadil/bidslake#39): do the parallel-read ordered constructions keep
# every file's line order when DuckDB splits one file across several threads?
#
# Usage: exp1c_order_stress.sh FILELIST [REPS]
#   FILELIST  absolute TSV paths whose first column is the file's own 1-based line
#             number, so a row's correct index is known from the row itself. Include at
#             least one file large enough (tens of MB) for DuckDB to scan in parallel.
#   REPS      runs per variant (default 10); a race may only show once in several.
#
# Output: CSV: variant,run,rows,misnumbered. Any nonzero `misnumbered` rejects a variant.
set -euo pipefail

filelist=$1
reps=${2:-10}
duck=${DUCK:-/Users/psadil/.pixi/envs/duckdb-cli/bin/duckdb}

files=$(sed "s/.*/'&'/" "$filelist" | paste -sd, -)
opts="delim='\t', header=false, auto_detect=false, \
columns={'c0':'VARCHAR','c1':'VARCHAR','c2':'VARCHAR'}, null_padding=true, \
strict_mode=false, ignore_errors=true, filename='__src'"

variant_sql() {
  case $1 in
    shipped) echo "INSERT INTO t SELECT raw.__src, raw.c0, \
(raw.__grn - MIN(raw.__grn) OVER (PARTITION BY raw.__src)) \
FROM (SELECT __src, c0, row_number() OVER () AS __grn FROM read_csv([$files], $opts, parallel=false)) AS raw;" ;;
    ctas_then_number) echo "CREATE TEMP TABLE raw AS SELECT __src, c0 FROM read_csv([$files], $opts); \
INSERT INTO t SELECT r.__src, r.c0, row_number() OVER (PARTITION BY r.__src ORDER BY r.rowid) - 1 \
FROM (SELECT rowid, __src, c0 FROM raw) AS r; DROP TABLE raw;" ;;
    cte_materialized) echo "INSERT INTO t WITH raw AS MATERIALIZED (SELECT __src, c0 FROM read_csv([$files], $opts)) \
SELECT r.__src, r.c0, (r.__grn - MIN(r.__grn) OVER (PARTITION BY r.__src)) \
FROM (SELECT __src, c0, row_number() OVER () AS __grn FROM raw) AS r;" ;;
    cte_materialized_partitioned) echo "INSERT INTO t WITH raw AS MATERIALIZED (SELECT __src, c0 FROM read_csv([$files], $opts)) \
SELECT r.__src, r.c0, row_number() OVER (PARTITION BY r.__src ORDER BY r.__grn) - 1 \
FROM (SELECT __src, c0, row_number() OVER () AS __grn FROM raw) AS r;" ;;
  esac
}

echo "variant,run,rows,misnumbered"
for variant in ${VARIANTS:-shipped ctas_then_number cte_materialized cte_materialized_partitioned}; do
  for ((i = 1; i <= reps; i++)); do
    out=$(printf 'CREATE TABLE t (src VARCHAR, c0 VARCHAR, idx BIGINT);\n%s\n%s\n' \
      "$(variant_sql "$variant")" \
      "SELECT count(*) || ',' || count(*) FILTER (WHERE idx <> c0::BIGINT - 1) FROM t;" |
      "$duck" :memory: -no-agent -noheader -list 2>&1)
    if grep -q "Error" <<<"$out"; then
      echo "error in $variant: $(grep -m1 Error <<<"$out")" >&2
      exit 1
    fi
    echo "$variant,$i,$(tail -1 <<<"$out")"
  done
done
