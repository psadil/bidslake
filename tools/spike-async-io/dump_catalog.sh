#!/usr/bin/env bash
# Dump every non-empty table of one bidslake catalog as CSV, `ORDER BY ALL`, through one fixed
# DuckDB CLI, so two catalogs can be compared with `diff -r` (psadil/bidslake#39).
#
# Usage: dump_catalog.sh CATALOG OUTDIR
# Env:   DUCK (DuckDB CLI binary; default the pixi env's)
#
# `bidslake_meta` is left out: it records the build. Everything else in a catalog is a
# function of the input files.
set -euo pipefail

db=$1
out=$2
duck=${DUCK:-/Users/psadil/.pixi/envs/duckdb-cli/bin/duckdb}
mkdir -p "$out"
sql=""
while IFS= read -r t; do
  [[ -z $t ]] && continue
  sql+="COPY (SELECT * FROM \"$t\" ORDER BY ALL) TO '$out/$t.csv' (HEADER);"
done < <("$duck" -no-agent -readonly "$db" -noheader -list -c \
  "SELECT table_name FROM duckdb_tables() WHERE table_name <> 'bidslake_meta' AND estimated_size > 0 ORDER BY 1")
if [[ -n $sql ]]; then
  "$duck" -no-agent -readonly "$db" -c "$sql" >/dev/null
fi
