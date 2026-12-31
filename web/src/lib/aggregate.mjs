/**
 * Turns a benchmark run's summary (bench/suite/summarize.py) into the figures the site shows.
 *
 * @typedef {import('./types').Series} Series
 * @typedef {import('./types').Metric} Metric
 * @typedef {{ median: number, min: number, max: number, rounds: number, values: number[] }} SummarySeries
 * @typedef {{ metric: string, unit: string, better: 'lower' | 'higher' | 'info',
 *   tug?: SummarySeries, docker?: SummarySeries }} SummaryRow
 * @typedef {{ section: string, rows: SummaryRow[] }} SummarySection
 */

/** A metric is stable when max/min across rounds is at most this, for both engines. */
export const STABLE_SPREAD = 1.5;

/**
 * Metrics the pages refer to by id. Every other row of a section in GROUPS is published too, with an id
 * made from its group and name.
 * @type {(Pick<Metric, 'id' | 'group' | 'label'> & { section: string, metric: string })[]}
 */
export const NAMED = [
  { id: 'start-bridge-p50', group: 'startup', section: 'Startup (tug-bench, 30 runs a round)', metric: 'run --rm true (bridge net) p50', label: 'Bridge network, median' },
  { id: 'start-bridge-p95', group: 'startup', section: 'Startup (tug-bench, 30 runs a round)', metric: 'run --rm true (bridge net) p95', label: 'Bridge network, 95th percentile' },
  { id: 'start-none-p50', group: 'startup', section: 'Startup (tug-bench, 30 runs a round)', metric: 'run --rm true (no net) p50', label: 'No network, median' },
  { id: 'start-none-p95', group: 'startup', section: 'Startup (tug-bench, 30 runs a round)', metric: 'run --rm true (no net) p95', label: 'No network, 95th percentile' },
  { id: 'start-bridge-mean', group: 'startup', section: 'Startup (tug-bench, 30 runs a round)', metric: 'run --rm true (bridge net) mean', label: 'Bridge network, mean' },
  { id: 'start-none-mean', group: 'startup', section: 'Startup (tug-bench, 30 runs a round)', metric: 'run --rm true (no net) mean', label: 'No network, mean' },
  { id: 'logs-lines', group: 'logs', section: 'Logs (tug-bench)', metric: 'logs read 100k lines p50', label: 'Read a 100,000-line log, median' },
  { id: 'remove-50', group: 'startup', section: 'Memory (tug-bench, 50 containers)', metric: 'rm -f 50 containers', label: 'Remove 50 running containers' },
  { id: 'idle-rss', group: 'memory', section: 'Idle daemon memory', metric: 'daemon RSS, after restarting the daemons', label: 'Daemon, idle after a fresh start' },
  { id: 'idle-rss-used', group: 'memory', section: 'Memory (tug-bench, 50 containers)', metric: 'daemon RSS', label: 'Daemon, idle after the startup and log rounds' },
  { id: 'container-rss', group: 'memory', section: 'Memory (tug-bench, 50 containers)', metric: 'engine RSS per container', label: 'Engine, per running container' },
  { id: 'shim-rss', group: 'memory', section: 'Memory (tug-bench, 50 containers)', metric: 'shim RSS (mean)', label: 'Of which: shim process' },
  { id: 'logs-read', group: 'logs', section: 'Logs (tug-bench)', metric: 'logs read 64 MiB', label: 'Read 64 MiB of logs' },
  { id: 'pull-nginx', group: 'pull', section: 'Image pulls (cold, network-bound)', metric: 'pull nginx:latest', label: 'nginx:latest' },
  { id: 'pull-python', group: 'pull', section: 'Image pulls (cold, network-bound)', metric: 'pull python:3-slim', label: 'python:3-slim' },
  { id: 'pull-redis', group: 'pull', section: 'Image pulls (cold, network-bound)', metric: 'pull redis:latest', label: 'redis:latest' },
  { id: 'pull-node', group: 'pull', section: 'Image pulls (cold, network-bound)', metric: 'pull node:22-slim', label: 'node:22-slim' },
  { id: 'ops-exec', group: 'ops', section: 'Container and CLI operations (hyperfine)', metric: 'exec true', label: 'exec true' },
  { id: 'ops-ps-100', group: 'ops', section: 'Container and CLI operations (hyperfine)', metric: 'ps, 100 containers', label: 'ps, 100 containers' },
  { id: 'ops-run-detach', group: 'ops', section: 'Container and CLI operations (hyperfine)', metric: 'run -d', label: 'run -d' },
  { id: 'ops-stop', group: 'ops', section: 'Container and CLI operations (hyperfine)', metric: 'stop (container exits on SIGTERM)', label: 'stop (container exits on SIGTERM)' },
  { id: 'cpu-bridge', group: 'cpu', section: 'CPU cost', metric: 'machine CPU per run --rm (bridge network)', label: 'Machine CPU per run, bridge network' },
  { id: 'cpu-none', group: 'cpu', section: 'CPU cost', metric: 'machine CPU per run --rm (no network)', label: 'Machine CPU per run, no network' },
  { id: 'burst-100', group: 'burst', section: 'Many containers at once', metric: 'start 100 in parallel (run -d)', label: 'Start 100 at once' },
  { id: 'ready-nginx', group: 'ready', section: 'Service ready time', metric: 'run -d -p nginx until the first HTTP 200', label: 'nginx: run until the first HTTP 200' },
  { id: 'http-loopback', group: 'http', section: 'HTTP to nginx (wrk, 2 threads, 50 connections, 15 s)', metric: 'requests a second, published port on 127.0.0.1', label: 'Requests a second, published port on 127.0.0.1' },
  { id: 'restart-daemon', group: 'restart', section: 'Daemon start', metric: 'daemon start until the CLI answers', label: 'Daemon start, until the CLI answers' },
];

/** Summary sections published in full, and the group their rows go in. */
export const GROUPS = {
  'Startup (tug-bench, 30 runs a round)': 'startup',
  'Memory (tug-bench, 50 containers)': 'memory',
  'Memory at other container counts': 'scale',
  'Idle daemon memory': 'memory',
  'Logs (tug-bench)': 'logs',
  'Image pulls (cold, network-bound)': 'pull',
  'Image pulls (already present)': 'pull-warm',
  'Disk use': 'disk',
  'Container and CLI operations (hyperfine)': 'ops',
  'Many containers at once': 'burst',
  'run --rm by image (hyperfine, no network)': 'images',
  'Streaming through an attached run (hyperfine)': 'stream',
  'Work inside the container (hyperfine, includes startup)': 'workload',
  'CPU cost': 'cpu',
  'Network throughput (iperf3, 10 s)': 'network',
  'HTTP to nginx (wrk, 2 threads, 50 connections, 15 s)': 'http',
  'Service ready time': 'ready',
  'Daemon start': 'restart',
};

/** @param {number[]} values */
export function median(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}

/** @param {number[]} rounds @returns {Series} */
export function summarize(rounds) {
  return { median: median(rounds), min: Math.min(...rounds), max: Math.max(...rounds), rounds };
}

/** One round can't show how much a figure varies, so it never counts as stable. */
/** @param {Series} series */
const isStable = (series) => series.rounds.length > 1 && series.max / series.min <= STABLE_SPREAD;

/** @param {string} text */
const slug = (text) => text.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '');

/** Commands keep their case when a label starts with one. */
const COMMANDS = new Set(['run', 'ps', 'rm', 'exec', 'inspect', 'logs', 'stats', 'restart', 'kill', 'create', 'start', 'stop', 'version', 'images', 'pull']);

/** @param {string} text */
const firstWord = (text) => /^[a-z]*/.exec(text)?.[0] ?? '';

/** @param {string} text @param {string} group */
const capitalize = (text, group) =>
  COMMANDS.has(firstWord(text)) && (group === 'ops' || firstWord(text) !== 'start')
    ? text
    : text.charAt(0).toUpperCase() + text.slice(1);

/**
 * @param {SummarySection[]} summary
 * @param {import('./types').Meta} meta
 * @param {import('./types').Condition[]} conditions
 * @param {{ partial?: boolean }} [options] A partial run repeats only some phases, so it may lack named metrics.
 * @returns {import('./types').Benchmarks}
 */
export function aggregate(summary, meta, conditions, { partial = false } = {}) {
  /** @type {Metric[]} */
  const metrics = [];
  const taken = new Set();
  for (const { section, rows } of summary) {
    const group = GROUPS[/** @type {keyof typeof GROUPS} */ (section)];
    if (!group) continue;
    for (const row of rows) {
      if (row.better === 'info' || !row.tug || !row.docker) continue;
      // A zero (tugd's CPU with idle containers) has no ratio; the written results give it instead.
      if (row.tug.median === 0 || row.docker.median === 0) continue;
      const named = NAMED.find((n) => n.section === section && n.metric === row.metric);
      const id = named?.id ?? `${group}-${slug(row.metric)}`;
      if (taken.has(id)) throw new Error(`two metrics would have the id ${id}`);
      taken.add(id);
      const tug = summarize(row.tug.values);
      const docker = summarize(row.docker.values);
      const lowerIsBetter = row.better !== 'higher';
      metrics.push({
        id,
        group: named?.group ?? group,
        label: named?.label || capitalize(row.metric, group),
        unit: row.unit,
        lowerIsBetter,
        tug,
        docker,
        ratio: lowerIsBetter ? docker.median / tug.median : tug.median / docker.median,
        stable: isStable(tug) && isStable(docker),
      });
    }
  }
  for (const n of partial ? [] : NAMED) {
    if (!taken.has(n.id)) throw new Error(`the summary has no "${n.metric}" in "${n.section}"`);
  }
  return { meta, conditions, metrics };
}
