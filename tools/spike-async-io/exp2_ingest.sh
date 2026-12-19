#!/usr/bin/env bash
# Experiment 2 (psadil/bidslake#39): whole `bidslake index` runs under the open-latency
# shim, so bidslake's Rust reads and DuckDB's reads both pay per-file latency.
#
# Usage: exp2_ingest.sh CONFIGS FIXTURES "LATENCIES_US" [REPS]
#   CONFIGS   space-separated `label=binary[;ENV=VAL[;ENV=VAL...]]` entries, e.g.
#             "v2=/path/bidslake v2_mat=/path/bidslake;BIDSLAKE_SPIKE_ORDERED_READ=materialize"
#   FIXTURES  space-separated `label=root[;extra,index,args]` (commas stand for spaces, since
#             the list itself is space-separated), e.g.
#             "fp=/data/fmriprep;--adapter,fmriprep,--no-bidsignore"
#   LATENCIES open delays in microseconds
#   REPS      runs per cell; the run with the lowest WALL is reported (default 3)
#
# Env: SHIM (liblatency_shim.dylib), OUT (scratch directory for the catalogs).
#
# Output: CSV: config,fixture,latency_us,wall_ms,process_ms,tabular_ms,prefetch_ms,
#              inherit_ms,commit_ms,opens,peak_in_flight,maxrss_mb
set -euo pipefail

configs=$1
fixtures=$2
latencies=$3
reps=${4:-3}
shim=${SHIM:?set SHIM to the built liblatency_shim.dylib}
out=${OUT:?set OUT to a scratch directory}
mkdir -p "$out"

phase() { # name, timing text -> ms
  awk -v name="$1" '$1 == "[timing]" {
      line = $0; sub(/^\[timing\] +/, "", line)
      if (index(line, name) == 1) { rest = substr(line, length(name) + 1); split(rest, f, " "); print f[1]; exit }
    }' <<<"$2"
}

echo "config,fixture,latency_us,wall_ms,process_ms,tabular_ms,prefetch_ms,inherit_ms,commit_ms,opens,peak_in_flight,maxrss_mb"
for fixture in $fixtures; do
  flabel=${fixture%%=*}
  fspec=${fixture#*=}
  froot=${fspec%%;*}
  fargs=""
  if [[ $fspec == *";"* ]]; then
    fargs=${fspec#*;}
    fargs=${fargs//,/ }
  fi
  for config in $configs; do
    clabel=${config%%=*}
    cspec=${config#*=}
    binary=${cspec%%;*}
    envs=()
    if [[ $cspec == *";"* ]]; then
      IFS=';' read -r -a envs <<<"${cspec#*;}"
    fi
    for lat in $latencies; do
      best="" row=""
      for ((i = 0; i < reps; i++)); do
        db="$out/$clabel-$flabel.duckdb"
        rm -f "$db" "$db.wal"
        # shellcheck disable=SC2086 # fargs is a list of flags
        text=$(env ${envs[@]+"${envs[@]}"} BIDSLAKE_TIMING=1 \
          DYLD_INSERT_LIBRARIES="$shim" LATENCY_PREFIX="$froot" LATENCY_OPEN_US="$lat" \
          "$binary" index --input "$froot" --output "$db" --dataset-id "$flabel" $fargs 2>&1 >/dev/null)
        if ! grep -q "latency-shim:" <<<"$text"; then
          echo "no shim line for $clabel/$flabel: the run was not measured" >&2
          echo "$text" | tail -5 >&2
          exit 1
        fi
        wall=$(grep -o 'WALL *[0-9]*' <<<"$text" | awk '{print $2}')
        if [[ -z $best ]] || ((wall < best)); then
          best=$wall
          row="$clabel,$flabel,$lat,$wall,$(phase process "$text"),$(phase 'tabular read_csv' "$text"),\
$(phase prefetch "$text"),$(phase inherit "$text"),$(phase commit "$text"),\
$(grep -o 'opens=[0-9]*' <<<"$text" | cut -d= -f2),\
$(grep -o 'peak_in_flight=[0-9]*' <<<"$text" | cut -d= -f2),\
$(grep -o 'maxrss_mb=[0-9.]*' <<<"$text" | cut -d= -f2)"
        fi
      done
      echo "$row"
    done
  done
done
