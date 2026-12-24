/**
 * Turns raw rsd-bench rounds into the figures the site shows.
 *
 * @typedef {import('./types').Round} Round
 * @typedef {import('./types').Series} Series
 * @typedef {import('./types').Metric} Metric
 */

/** A metric is stable when max/min across rounds is at most this, for both engines. */
export const STABLE_SPREAD = 1.5;

/**
 * Which rows of which kind of round to publish, and how to name them.
 * @type {(Pick<Metric, 'id' | 'group' | 'label' | 'unit'> & {
 *   kind: string, scenario: string, metric: string, higherIsBetter?: boolean })[]}
 */
export const METRICS = [
  { id: 'start-bridge-p50', kind: 'latency', scenario: 'run', metric: 'run --rm true (bridge net) p50', unit: 'ms', group: 'startup', label: 'Bridge network, median' },
  { id: 'start-bridge-p95', kind: 'latency', scenario: 'run', metric: 'run --rm true (bridge net) p95', unit: 'ms', group: 'startup', label: 'Bridge network, 95th percentile' },
  { id: 'start-none-p50', kind: 'latency', scenario: 'run', metric: 'run --rm true (no net) p50', unit: 'ms', group: 'startup', label: 'No network, median' },
  { id: 'start-none-p95', kind: 'latency', scenario: 'run', metric: 'run --rm true (no net) p95', unit: 'ms', group: 'startup', label: 'No network, 95th percentile' },
  { id: 'idle-rss', kind: 'memory', scenario: 'idle', metric: 'daemon RSS', unit: 'MiB', group: 'memory', label: 'Daemon, idle' },
  { id: 'container-rss', kind: 'memory', scenario: 'per-container', metric: 'engine RSS per container', unit: 'KiB', group: 'memory', label: 'Engine, per running container' },
  { id: 'shim-rss', kind: 'memory', scenario: 'per-container', metric: 'shim RSS (mean)', unit: 'KiB', group: 'memory', label: 'Of which: shim process' },
  { id: 'remove-50', kind: 'memory', scenario: 'per-container', metric: 'rm -f 50 containers', unit: 's', group: 'startup', label: 'Remove 50 running containers' },
  { id: 'logs-read', kind: 'latency', scenario: 'logs', metric: 'logs read 64 MiB', unit: 'MiB/s', group: 'logs', label: 'Read 64 MiB of logs', higherIsBetter: true },
  { id: 'pull-nginx', kind: 'pull', scenario: 'pull', metric: 'cold pull nginx:latest', unit: 's', group: 'pull', label: 'nginx:latest' },
  { id: 'pull-python', kind: 'pull', scenario: 'pull', metric: 'cold pull python:3-slim', unit: 's', group: 'pull', label: 'python:3-slim' },
];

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

/** @param {Series} series */
const isStable = (series) => series.max / series.min <= STABLE_SPREAD;

/**
 * @param {Round[]} rounds
 * @param {import('./types').Meta} meta
 * @param {import('./types').Condition[]} conditions
 * @returns {import('./types').Benchmarks}
 */
export function aggregate(rounds, meta, conditions) {
  const metrics = METRICS.map(({ kind, scenario, metric, higherIsBetter = false, ...shown }) => {
    const ofKind = rounds.filter((r) => r.kind === kind).sort((a, b) => a.round - b.round);
    if (ofKind.length === 0) throw new Error(`no ${kind} rounds`);
    /** @param {'rsd' | 'docker'} engine */
    const series = (engine) =>
      summarize(
        ofKind.map((r) => {
          const row = r.rows.find((x) => x.scenario === scenario && x.metric === metric);
          const value = row?.values[engine];
          if (typeof value !== 'number') throw new Error(`${kind}-${r.round}: no value for "${metric}" on ${engine}`);
          return value;
        }),
      );
    const rsd = series('rsd');
    const docker = series('docker');
    return {
      ...shown,
      lowerIsBetter: !higherIsBetter,
      rsd,
      docker,
      ratio: higherIsBetter ? rsd.median / docker.median : docker.median / rsd.median,
      stable: isStable(rsd) && isStable(docker),
    };
  });
  return { meta, conditions, metrics };
}
