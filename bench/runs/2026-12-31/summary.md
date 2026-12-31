## Startup (tug-bench, 30 runs a round)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| run --rm true (bridge net) p50 | 40.0 ms (32.0–54.1) | 267 ms (226–355) | 6.67× |
| run --rm true (bridge net) p95 | 56.7 ms (48.6–74.4) | 317 ms (255–428) | 5.58× |
| run --rm true (bridge net) mean | 39.8 ms (32.3–54.7) | 270 ms (230–360) | 6.79× |
| run --rm true (no net) p50 | 29.7 ms (13.6–43.7) | 171 ms (134–246) | 5.76× |
| run --rm true (no net) p95 | 50.5 ms (40.3–72.0) | 204 ms (174–303) | 4.03× |
| run --rm true (no net) mean | 30.0 ms (19.8–42.2) | 171 ms (134–246) | 5.68× |

## Logs (tug-bench)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| logs read 64 MiB | 958 MiB/s (256–1929) | 134 MiB/s (116–141) | 7.13× |
| bytes read | 67174464 (67174464–67174464) | 67174464 (67174464–67174464) |  |
| logs read 100k lines p50 | 18.4 ms (7.29–71.5) | 228 ms (199–258) | 12× |

## Memory (tug-bench, 50 containers)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| daemon RSS | 12.5 MiB (12.0–12.6) | 135 MiB (124–137) | 11× |
| daemon processes | 1.00 (1.00–1.00) | 2.00 (2.00–2.00) |  |
| engine RSS per container | 1584 KiB (1553–1588) | 11449 KiB (11368–11708) | 7.23× |
| shim RSS (mean) | 1582 KiB (1553–1588) | 11294 KiB (11229–11315) | 7.14× |
| rm -f 50 containers | 0.399 s (0.298–0.593) | 4.04 s (3.89–4.12) | 10× |

## Idle daemon memory

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| daemon RSS, after restarting the daemons | 8.28 MiB | 126 MiB | 15× |

## CPU cost

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| machine CPU per run --rm (no network) | 38.6 ms (9.30–39.1) | 361 ms (118–429) | 9.34× |
| daemon CPU per run --rm (no network) | 5.10 ms (2.30–5.50) | 81.5 ms (41.7–90.2) | 16× |
| wall time per run --rm, 100 in a row (no network) | 36.7 ms (14.4–37.5) | 214 ms (118–238) | 5.84× |
| machine CPU per run --rm (bridge network) | 83.6 ms (33.7–87.9) | 427 ms (160–450) | 5.11× |
| daemon CPU per run --rm (bridge network) | 14.8 ms (10.2–15.2) | 104 ms (59.6–105) | 7.01× |
| wall time per run --rm, 100 in a row (bridge network) | 49.5 ms (29.5–50.9) | 303 ms (203–312) | 6.13× |
| daemon CPU over 60 s with 50 idle containers | 0.000 ms (0.000–0.000) | 90.0 ms (60.0–100) |  |

