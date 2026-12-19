"""Summarize DuckDB HTTP logs written to stdout (psadil/bidslake#39).

Feed it the stdout of a process run with DuckDB's logger on and its sink set to stdout, e.g.
BIDSLAKE_DUCKDB_SETTINGS="enable_logging=true,logging_sink=stdout,logging_mode=ENABLE_SELECTED,
enabled_log_types=HTTP,logging_level=DEBUG".

Prints requests per method, distinct URLs, GETs per URL, ranged GETs, the peak number of
requests in flight (from each request's start_time and duration_us), and the mean duration per
method.

Usage: python3 -I http_log_summary.py < stdout.txt
"""

import collections
import datetime
import re
import sys

# DuckDB 2.0 logs duration_us as well as duration_ms; 1.5 logs only duration_ms.
REQ = re.compile(
    r"'request': \{'type': (?P<method>[A-Z]+), 'url': '(?P<url>[^']*)'.*?"
    r"'start_time': '(?P<start>[^']*)', 'duration_ms': (?P<ms>\d+)"
    r"(?:, 'duration_us': (?P<us>\d+))?"
)
RANGE = re.compile(r"Range='bytes=(\d+)-(\d+)'")


def main() -> None:
    methods: collections.Counter[str] = collections.Counter()
    method_us: collections.Counter[str] = collections.Counter()
    gets_per_url: collections.Counter[str] = collections.Counter()
    ranged = 0
    bytes_ranged = 0
    events: list[tuple[datetime.datetime, int]] = []
    for line in sys.stdin:
        if "\tHTTP\t" not in line:
            continue
        m = REQ.search(line)
        if not m:
            continue
        us = int(m["us"]) if m["us"] else int(m["ms"]) * 1000
        methods[m["method"]] += 1
        method_us[m["method"]] += us
        if m["method"] == "GET":
            gets_per_url[m["url"]] += 1
            r = RANGE.search(line[: line.find("'response'")])
            if r:
                ranged += 1
                bytes_ranged += int(r[2]) - int(r[1]) + 1
        stamp, _, frac = m["start"].partition(".")
        start = datetime.datetime.fromisoformat(f"{stamp}.{frac.ljust(6, '0')}")
        end = start + datetime.timedelta(microseconds=us)
        events += [(start, 1), (end, -1)]
    live = peak = 0
    for _, step in sorted(events, key=lambda e: (e[0], e[1])):
        live += step
        peak = max(peak, live)
    total = sum(methods.values())
    per_url = collections.Counter(gets_per_url.values())
    print(
        f"requests={total} "
        + " ".join(f"{k}={v}" for k, v in sorted(methods.items()))
        + f" distinct_get_urls={len(gets_per_url)} ranged_gets={ranged}"
        f" ranged_bytes={bytes_ranged} gets_per_url={dict(sorted(per_url.items()))}"
        f" peak_in_flight={peak} avg_ms="
        + ",".join(
            f"{k}:{method_us[k] / methods[k] / 1000:.0f}" for k in sorted(methods)
        )
    )


if __name__ == "__main__":
    main()
