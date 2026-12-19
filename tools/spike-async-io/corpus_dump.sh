#!/usr/bin/env bash
# Corpus equivalence for psadil/bidslake#39: index every bids-examples dataset with one
# binary and dump each catalog with dump_catalog.sh, so two runs compare with `diff -r`.
#
# Usage: corpus_dump.sh BINARY OUTDIR [ENV=VAL ...]
#   BINARY  the bidslake binary to index with
#   OUTDIR  created; holds OUTDIR/<dataset>/<table>.csv (catalogs go to OUTDIR/.catalogs and
#           are deleted once dumped)
#   ENV=VAL environment for the indexing runs, e.g. BIDSLAKE_SPIKE_ORDERED_READ=materialize
#
# Env: DUCK (DuckDB CLI binary, passed to dump_catalog.sh), CORPUS (default the repo's
#      bids-examples checkout), JOBS (datasets indexed at once; default 6).
set -euo pipefail

binary=$1
out=$2
shift 2
here=$(cd "$(dirname "$0")" && pwd)
corpus=${CORPUS:-$here/../../crates/bidslake/tests/bids-examples}
jobs=${JOBS:-6}
mkdir -p "$out/.catalogs"

export BINARY="$binary" OUT="$out" HERE="$here" ENVS_FLAT="$*"
# -H: the repo's bids-examples path is a symlink into third_party/, which a plain find
# would not descend.
find -H "$corpus" -mindepth 2 -maxdepth 2 -name dataset_description.json -print0 |
  xargs -0 -n1 dirname |
  xargs -P "$jobs" -I{} bash -c '
    set -euo pipefail
    dir=$1 name=$(basename "$1")
    db="$OUT/.catalogs/$name.duckdb"
    rm -f "$db" "$db.wal"
    envs=()
    if [[ -n $ENVS_FLAT ]]; then read -r -a envs <<<"$ENVS_FLAT"; fi
    if ! env "${envs[@]+"${envs[@]}"}" "$BINARY" index --input "$dir" --output "$db" \
      --dataset-id "$name" >/dev/null 2>"$OUT/.catalogs/$name.stderr"; then
      echo "$name: index failed" >&2
      exit 0
    fi
    bash "$HERE/dump_catalog.sh" "$db" "$OUT/$name"
    rm -f "$db" "$db.wal"
  ' _ {}
dumped=$(find "$out" -mindepth 1 -maxdepth 1 -type d ! -name .catalogs | wc -l | tr -d ' ')
echo "datasets dumped: $dumped, tables: $(find "$out" -name '*.csv' | wc -l | tr -d ' ')"
# An empty corpus diffs clean against anything, so refuse to report one as a result.
if ((dumped == 0)); then
  echo "no datasets dumped from $corpus" >&2
  exit 1
fi
