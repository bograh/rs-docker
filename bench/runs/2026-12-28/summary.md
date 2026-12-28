## Startup (tug-bench, 30 runs a round)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| run --rm true (bridge net) p50 | 38.9 ms (33.8–40.3) | 192 ms (172–208) | 4.94× |
| run --rm true (bridge net) p95 | 56.8 ms (50.6–60.5) | 230 ms (207–449) | 4.05× |
| run --rm true (bridge net) mean | 40.9 ms (37.7–43.4) | 193 ms (173–229) | 4.73× |
| run --rm true (no net) p50 | 20.5 ms (16.8–28.4) | 118 ms (103–126) | 5.78× |
| run --rm true (no net) p95 | 40.2 ms (33.7–52.7) | 143 ms (138–153) | 3.57× |
| run --rm true (no net) mean | 22.1 ms (19.2–30.4) | 118 ms (109–128) | 5.37× |

## Logs (tug-bench)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| logs read 64 MiB | 783 MiB/s (695–919) | 140 MiB/s (138–157) | 5.57× |
| bytes read | 67174464 (67174464–67174464) | 67174464 (67174464–67174464) |  |
| logs read 100k lines p50 | 9.41 ms (8.34–11.6) | 202 ms (143–221) | 21× |

## Memory (tug-bench, 50 containers)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| daemon RSS | 126 MiB (125–126) | 169 MiB (157–176) | 1.34× |
| daemon processes | 1.00 (1.00–1.00) | 2.00 (2.00–2.00) |  |
| engine RSS per container | 1337 KiB (1333–1361) | 11614 KiB (11489–11761) | 8.69× |
| shim RSS (mean) | 1336 KiB (1333–1361) | 11307 KiB (11277–11360) | 8.46× |
| rm -f 50 containers | 0.392 s (0.382–0.417) | 4.04 s (3.89–4.18) | 10× |

## Memory at other container counts

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| engine RSS per container, 10 containers | 1331 KiB (1323–1341) | 11372 KiB (11272–11578) | 8.55× |
| shim RSS (mean), 10 containers | 1331 KiB (1316–1341) | 11362 KiB (11222–11382) | 8.54× |
| rm -f 10 containers | 0.107 s (0.098–0.126) | 0.865 s (0.745–0.916) | 8.05× |
| engine RSS per container, 100 containers | 1308 KiB (1295–1309) | 11710 KiB (11695–11755) | 8.95× |
| shim RSS (mean), 100 containers | 1303 KiB (1295–1306) | 11324 KiB (11320–11330) | 8.69× |
| rm -f 100 containers | 0.957 s (0.911–1.03) | 6.81 s (6.67–7.01) | 7.11× |
| engine RSS per container, 200 containers | 1316 KiB (1198–1321) | 11713 KiB (11673–11746) | 8.90× |
| shim RSS (mean), 200 containers | 1315 KiB (1198–1316) | 11302 KiB (11281–11326) | 8.59× |
| rm -f 200 containers | 1.93 s (1.71–1.96) | 12.2 s (12.0–12.4) | 6.32× |

## Idle daemon memory

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| daemon RSS, after restarting the daemons | 6.61 MiB | 126 MiB | 19× |

## Image pulls (cold, network-bound)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| pull nginx:latest | 0.598 s (0.575–0.622) | 1.45 s (1.41–1.97) | 2.42× |
| downloaded for nginx:latest | 64.3 MB (64.3–64.5) | 67.4 MB (67.3–67.5) |  |
| pull python:3-slim | 0.476 s (0.462–0.509) | 1.20 s (1.14–1.23) | 2.52× |
| downloaded for python:3-slim | 44.8 MB (44.7–44.8) | 47.2 MB (47.1–47.2) |  |
| pull redis:latest | 0.522 s (0.512–0.527) | 1.33 s (1.32–1.34) | 2.55× |
| downloaded for redis:latest | 59.2 MB (59.2–59.4) | 61.5 MB (61.4–61.5) |  |
| pull node:22-slim | 0.609 s (0.598–0.807) | 1.70 s (1.67–1.74) | 2.79× |
| downloaded for node:22-slim | 80.4 MB (80.3–80.5) | 83.3 MB (83.2–83.3) |  |

## Image pulls (already present)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| pull nginx:latest again | 154 ms (146–157) | 225 ms (212–239) | 1.46× |
| pull python:3-slim again | 157 ms (150–168) | 229 ms (201–242) | 1.47× |
| pull redis:latest again | 157 ms (152–161) | 225 ms (215–259) | 1.44× |
| pull node:22-slim again | 151 ms (149–159) | 232 ms (218–234) | 1.54× |

## Disk use

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| image size nginx:latest (as each engine reports it) | 156 MiB | 230 MiB |  |
| image size python:3-slim (as each engine reports it) | 117 MiB | 175 MiB |  |
| image size redis:latest (as each engine reports it) | 148 MiB | 213 MiB |  |
| image size node:22-slim (as each engine reports it) | 216 MiB | 311 MiB |  |
| storage on disk, the same 6 images (du) | 580 MiB | 806 MiB | 1.39× |

## Container and CLI operations (hyperfine)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| create | 1.15 ms (1.13–1.50) | 26.8 ms (21.1–28.5) | 23× |
| exec true | 1.05 ms (0.933–1.09) | 34.6 ms (29.0–36.4) | 33× |
| images | 0.533 ms (0.508–0.584) | 22.7 ms (22.4–25.4) | 43× |
| inspect | 0.551 ms (0.521–0.581) | 12.5 ms (10.8–12.7) | 23× |
| kill | 0.970 ms (0.872–1.06) | 106 ms (105–109) | 109× |
| logs (1,000 lines) | 0.649 ms (0.579–0.677) | 14.0 ms (13.2–15.6) | 22× |
| logs --tail 10 | 0.566 ms (0.565–0.615) | 12.4 ms (11.9–12.5) | 22× |
| ps, 1 container | 0.518 ms (0.514–0.599) | 14.7 ms (13.1–18.1) | 28× |
| ps, 100 containers | 0.759 ms (0.745–0.897) | 162 ms (157–162) | 213× |
| ps -a, 100 containers | 0.844 ms (0.800–0.846) | 164 ms (158–173) | 195× |
| restart -t 1 | 71.1 ms (67.5–71.4) | 205 ms (202–213) | 2.89× |
| rm -f a running container | 8.37 ms (7.55–8.48) | 113 ms (110–114) | 13× |
| rm a stopped container | 3.09 ms (2.92–3.32) | 14.4 ms (11.9–14.6) | 4.66× |
| run -d | 25.3 ms (24.1–26.2) | 95.1 ms (91.9–104) | 3.75× |
| run --rm true with 100 containers running | 41.0 ms (35.5–41.3) | 206 ms (200–211) | 5.03× |
| start | 24.4 ms (22.2–24.9) | 82.2 ms (76.3–86.5) | 3.37× |
| stats --no-stream | 102 ms (102–103) | 2003 ms (2003–2003) | 20× |
| stop (container exits on SIGTERM) | 47.6 ms (46.8–50.9) | 145 ms (133–146) | 3.04× |
| version | 0.552 ms (0.501–0.596) | 14.3 ms (11.7–14.8) | 26× |

## run --rm by image (hyperfine, no network)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| run --rm alpine:latest | 24.4 ms (24.2–24.6) | 114 ms (108–117) | 4.68× |
| run --rm nginx:latest | 25.0 ms (24.9–34.0) | 122 ms (108–130) | 4.90× |
| run --rm node:22-slim | 22.7 ms (22.0–24.4) | 123 ms (120–128) | 5.43× |
| run --rm python:3-slim | 23.6 ms (19.1–23.9) | 120 ms (118–128) | 5.07× |

## Streaming through an attached run (hyperfine)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| 64 MiB through stdin | 231 ms (172–241) | 277 ms (265–280) | 1.20× |
| 256 MiB to stdout | 877 ms (876–894) | 2016 ms (2012–2017) | 2.30× |
| 200,000 lines to stdout | 40.0 ms (32.1–45.3) | 249 ms (247–261) | 6.21× |

## Work inside the container (hyperfine, includes startup)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| SHA-256 of 1 GiB | 3840 ms (3838–3968) | 3940 ms (3933–4071) | 1.03× (ranges overlap) |
| 1,000 process spawns | 144 ms (139–163) | 237 ms (232–343) | 1.64× |
| read node:22-slim's /usr and /opt | 130 ms (126–150) | 240 ms (206–260) | 1.84× |
| copy /usr 3 times in the rootfs | 39.9 ms (32.3–45.8) | 140 ms (140–182) | 3.51× |
| write 1 GiB to the rootfs (fsync) | 204 ms (199–281) | 298 ms (291–387) | 1.46× |

## Many containers at once

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| start 10 in parallel (run -d) | 0.138 s (0.131–0.138) | 0.330 s (0.323–0.346) | 2.40× |
| rm -f 10 in one command | 0.089 s (0.082–0.090) | 0.913 s (0.828–0.925) | 10× |
| start 10 one after another (run -d) | 0.202 s (0.190–0.223) | 1.00 s (0.972–1.07) | 4.95× |
| start 25 in parallel (run -d) | 0.320 s (0.289–0.329) | 0.805 s (0.785–0.823) | 2.52× |
| rm -f 25 in one command | 0.214 s (0.203–0.215) | 2.11 s (2.09–2.12) | 9.87× |
| start 25 one after another (run -d) | 0.483 s (0.481–0.490) | 2.77 s (2.60–2.90) | 5.75× |
| start 50 in parallel (run -d) | 0.624 s (0.601–0.668) | 1.64 s (1.63–2.39) | 2.63× |
| rm -f 50 in one command | 0.426 s (0.397–0.440) | 4.43 s (4.19–4.86) | 10× |
| start 50 one after another (run -d) | 0.968 s (0.799–1.06) | 5.35 s (5.26–6.22) | 5.53× |
| start 100 in parallel (run -d) | 1.31 s (1.26–1.36) | 3.22 s (3.22–3.76) | 2.45× |
| rm -f 100 in one command | 0.842 s (0.842–0.871) | 7.18 s (7.07–7.20) | 8.52× |
| start 100 one after another (run -d) | 2.14 s (2.11–2.21) | 10.8 s (10.4–10.9) | 5.03× |

## CPU cost

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| machine CPU per run --rm (no network) | 13.6 ms (12.8–24.1) | 126 ms (123–163) | 9.26× |
| daemon CPU per run --rm (no network) | 3.30 ms (3.00–4.80) | 44.0 ms (43.9–55.6) | 13× |
| wall time per run --rm, 100 in a row (no network) | 31.7 ms (25.0–44.8) | 124 ms (120–145) | 3.91× |
| machine CPU per run --rm (bridge network) | 43.9 ms (43.7–50.9) | 186 ms (155–213) | 4.25× |
| daemon CPU per run --rm (bridge network) | 12.6 ms (12.6–14.0) | 62.5 ms (55.4–71.2) | 4.96× |
| wall time per run --rm, 100 in a row (bridge network) | 41.9 ms (40.2–44.1) | 213 ms (198–231) | 5.08× |
| daemon CPU over 60 s with 50 idle containers | 0.000 ms (0.000–0.000) | 70.0 ms (60.0–90.0) |  |

## Network throughput (iperf3, 10 s)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| host to container, to the container's IP | 85.1 Gbit/s (81.9–116) | 87.3 Gbit/s (70.6–121) | Docker 1.03× (ranges overlap) |
| container to host, to the container's IP | 84.7 Gbit/s (67.1–97.0) | 77.0 Gbit/s (67.6–103) | 1.10× (ranges overlap) |
| host to container, published port on 127.0.0.1 | 85.9 Gbit/s (85.8–108) | 69.7 Gbit/s (50.1–76.2) | 1.23× |
| container to host, published port on 127.0.0.1 | 86.3 Gbit/s (55.6–100) | 59.8 Gbit/s (45.4–73.7) | 1.44× (ranges overlap) |
| host to container, published port on the host IP | 105 Gbit/s (74.9–109) | 97.8 Gbit/s (64.3–113) | 1.07× (ranges overlap) |
| container to host, published port on the host IP | 93.9 Gbit/s (83.1–106) | 82.5 Gbit/s (68.2–97.3) | 1.14× (ranges overlap) |

## HTTP to nginx (wrk, 2 threads, 50 connections, 15 s)

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| requests a second, to the container's IP | 135663 req/s (122395–148819) | 116601 req/s (115007–151205) | 1.16× (ranges overlap) |
| median latency, to the container's IP | 0.227 ms (0.225–0.259) | 0.341 ms (0.259–0.358) | 1.50× (ranges overlap) |
| 99th percentile latency, to the container's IP | 4.49 ms (4.21–5.16) | 4.31 ms (3.65–5.47) | Docker 1.04× (ranges overlap) |
| requests a second, published port on 127.0.0.1 | 131267 req/s (83582–151131) | 65254 req/s (60975–74008) | 2.01× |
| median latency, published port on 127.0.0.1 | 0.236 ms (0.200–0.246) | 0.695 ms (0.611–0.730) | 2.94× |
| 99th percentile latency, published port on 127.0.0.1 | 4.70 ms (4.34–1090) | 4.61 ms (3.93–6.41) | Docker 1.02× (ranges overlap) |
| requests a second, published port on the host IP | 131236 req/s (123903–143299) | 117614 req/s (104386–141019) | 1.12× (ranges overlap) |
| median latency, published port on the host IP | 0.222 ms (0.188–0.241) | 0.328 ms (0.282–0.383) | 1.48× |
| 99th percentile latency, published port on the host IP | 5.03 ms (4.20–5.13) | 4.69 ms (4.34–5.03) | Docker 1.07× (ranges overlap) |
| 500 sequential curl requests, new connection each | 2.77 s (2.30–3.64) | 3.43 s (3.31–3.74) | 1.24× (ranges overlap) |

## Service ready time

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| run -d -p nginx until the first HTTP 200 | 59.9 ms (42.0–66.5) | 176 ms (127–177) | 2.93× |

## Daemon start

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| daemon start until the CLI answers | 36.6 ms (25.2–38.6) | 951 ms (842–967) | 26× |
| daemon start, Docker including containerd | 36.6 ms (25.2–38.6) | 977 ms (802–1012) | 27× |
| first run --rm after a start | 36.6 ms (27.5–43.2) | 189 ms (102–206) | 5.18× |
