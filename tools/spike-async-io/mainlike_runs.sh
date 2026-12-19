#!/usr/bin/env bash
# Re-check (psadil/bidslake#39): async I/O on vs off, with the spike build configured to match
# main's read paths after #42 and #43: the materialized ordered read, and the DuckDB-only S3
# backend with httpfs's metadata cache. main itself has no switch for DuckDB settings.
#
# Usage: mainlike_runs.sh
# Env:   BINARY  a spike build of `bidslake` (any features)
#        SHIM    the built liblatency_shim.dylib
#        FX_FP   an fMRIPrep fixture root (indexed with --adapter fmriprep --no-bidsignore)
#        FX_RAW  a raw BIDS fixture root
#        OUT     scratch directory for catalogs and CSVs
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
b=${BINARY:?} shim=${SHIM:?} fp=${FX_FP:?} raw=${FX_RAW:?} out=${OUT:?}
mkdir -p "$out"
main="BIDSLAKE_SPIKE_ORDERED_READ=materialize;BIDSLAKE_S3_BACKEND=duckdb"
off="BIDSLAKE_DUCKDB_SETTINGS=async_threads=0,read_ahead_depth=0"
configs="main=$b;$main main_async_off=$b;$main;$off"

echo "== shim"
SHIM=$shim OUT=$out/shim bash "$here/exp2_ingest.sh" "$configs" \
  "fp=$fp;--adapter,fmriprep,--no-bidsignore raw=$raw" "0 10000" 3 | tee "$out/mainlike_shim.csv"

echo "== s3"
OUT=$out/s3 bash "$here/exp3_s3.sh" "$configs" "ds000001 ds000117" 5 > "$out/mainlike_s3.csv"
printf "SET VARIABLE exp3_csv = '%s';\n.read %s\n" "$out/mainlike_s3.csv" "$here/summarize_exp3.sql" | duckdb

echo "== threads (peak of ps -M during a local ingest at 10 ms per open)"
for cfg in "main|" "main_async_off|$off"; do
  label=${cfg%%|*} extra=${cfg#*|}
  for rep in 1 2 3; do
    db=$out/threads.duckdb
    rm -f "$db" "$db.wal"
    env BIDSLAKE_SPIKE_ORDERED_READ=materialize ${extra:+"$extra"} \
      DYLD_INSERT_LIBRARIES="$shim" LATENCY_PREFIX="$raw" LATENCY_OPEN_US=10000 \
      "$b" index --input "$raw" --output "$db" --dataset-id raw >/dev/null 2>&1 &
    pid=$! peak=0
    while kill -0 $pid 2>/dev/null; do
      n=$(ps -M -p $pid 2>/dev/null | tail -n +2 | wc -l | tr -d ' ')
      ((n > peak)) && peak=$n
      sleep 0.05
    done
    wait $pid
    echo "$label rep$rep exit=$? peak_threads=$peak"
  done
done
