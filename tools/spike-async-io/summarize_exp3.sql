-- Summarize exp3_s3.sh output: min / median / max wall and the median of each phase, per
-- config and dataset. Usage: duckdb -c ".read summarize_exp3.sql" with exp3_s3.csv in the cwd,
-- or set the path below.
SELECT dataset, config, count(*) AS runs,
       round(min(wall_ms) / 1000, 2) AS wall_min_s,
       round(median(wall_ms) / 1000, 2) AS wall_med_s,
       round(max(wall_ms) / 1000, 2) AS wall_max_s,
       round(median(walk_ms) / 1000, 2) AS walk_med_s,
       round(median(prefetch_ms) / 1000, 2) AS prefetch_med_s,
       round(median(tabular_ms) / 1000, 2) AS tabular_med_s,
       round(median(unaccounted_ms) / 1000, 2) AS unacc_med_s,
       sum((exit <> 0)::INT) AS failed
FROM read_csv(getvariable('exp3_csv'))
GROUP BY ALL
ORDER BY dataset, wall_med_s;
