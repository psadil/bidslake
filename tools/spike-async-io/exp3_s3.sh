#!/usr/bin/env bash
# Experiment 3 (psadil/bidslake#39): whole anonymous `bidslake index` runs against real
# OpenNeuro S3. No shim: the network supplies the latency.
#
# Usage: exp3_s3.sh CONFIGS "DATASETS" [REPS]
#   CONFIGS   space-separated `label=binary[;ENV=VAL[;ENV=VAL...]]` entries, as in exp2_ingest.sh
#   DATASETS  space-separated OpenNeuro accession numbers, e.g. "ds000001 ds000117"
#   REPS      rounds (default 5)
#
# Configs run round-robin within each round, so drift in network conditions over the run
# lands on every config alike rather than on whichever ran last.
#
# Env: OUT (scratch directory for the catalogs), EXTRA_ARGS (extra `index` flags; commas
# stand for spaces).
#
# Output: one CSV row per run (min, median and spread are left to the reader):
#   round,config,dataset,exit,wall_ms,walk_ms,prefetch_ms,process_ms,tabular_ms,commit_ms,
#   unaccounted_ms,files,tabular_files,tabular_groups
set -uo pipefail

configs=$1
datasets=$2
reps=${3:-5}
out=${OUT:?set OUT to a scratch directory}
extra=${EXTRA_ARGS:-}
extra=${extra//,/ }
mkdir -p "$out"

phase() { # name, timing text -> ms
  awk -v name="$1" '$1 == "[timing]" {
      line = $0; sub(/^\[timing\] +/, "", line)
      if (index(line, name) == 1) { rest = substr(line, length(name) + 1); split(rest, f, " "); print f[1]; exit }
    }' <<<"$2"
}
count() { # name, timing text -> the counts line's name=N
  grep -o "[[:space:]]$1=[0-9]*" <<<"$2" | head -1 | cut -d= -f2
}

echo "round,config,dataset,exit,wall_ms,walk_ms,prefetch_ms,process_ms,tabular_ms,commit_ms,unaccounted_ms,files,tabular_files,tabular_groups"
for ((r = 1; r <= reps; r++)); do
  for ds in $datasets; do
    for config in $configs; do
      clabel=${config%%=*}
      cspec=${config#*=}
      binary=${cspec%%;*}
      envs=()
      if [[ $cspec == *";"* ]]; then
        IFS=';' read -r -a envs <<<"${cspec#*;}"
      fi
      db="$out/$clabel-$ds.duckdb"
      rm -f "$db" "$db.wal"
      # shellcheck disable=SC2086 # extra is a list of flags
      text=$(env ${envs[@]+"${envs[@]}"} BIDSLAKE_TIMING=1 \
        "$binary" index --input "s3://openneuro.org/$ds" --output "$db" --dataset-id "$ds" \
        --no-sign-request $extra 2>&1 >/dev/null)
      status=$?
      if ((status != 0)); then
        echo "$clabel/$ds round $r exited $status:" >&2
        tail -5 <<<"$text" >&2
      fi
      wall=$(grep -o 'WALL *[0-9]*' <<<"$text" | awk '{print $2}')
      unacc=$(grep -o 'unaccounted [0-9]*' <<<"$text" | awk '{print $2}')
      echo "$r,$clabel,$ds,$status,$wall,$(phase walk "$text"),$(phase prefetch "$text"),\
$(phase process "$text"),$(phase 'tabular read_csv' "$text"),$(phase commit "$text"),$unacc,\
$(count files "$text"),$(count tabular_files "$text"),$(count tabular_groups "$text")"
    done
  done
done
