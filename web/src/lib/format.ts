import data from '../data/benchmarks.json';
import rerunData from '../data/reruns.json';
import type { Benchmarks, Metric } from './types';

export const benchmarks = data as Benchmarks;

/** Partial runs after the main one, each repeating some phases to check fixes. Oldest first. */
export const reruns = rerunData as Benchmarks[];

/** A metric from a re-run, by run id. */
export function rerunMetric(runId: string, id: string): Metric {
  const run = reruns.find((r) => r.meta.runId === runId);
  if (!run) throw new Error(`no benchmark re-run "${runId}"`);
  const found = run.metrics.find((m) => m.id === id);
  if (!found) throw new Error(`no metric "${id}" in re-run ${runId}`);
  return found;
}

export function metric(id: string): Metric {
  const found = benchmarks.metrics.find((m) => m.id === id);
  if (!found) throw new Error(`no benchmark metric "${id}"`);
  return found;
}

/** About three significant digits, without going past two decimals. */
function digits(value: number): string {
  return value.toFixed(value < 10 ? 2 : value < 100 ? 1 : 0);
}

export function formatValue(value: number, unit: string): string {
  if (unit === 'ms') {
    if (value >= 1000) return `${digits(value / 1000)} s`;
    return value < 10 ? `${value.toFixed(value < 1 ? 2 : 1)} ms` : `${Math.round(value)} ms`;
  }
  if (unit === 'req/s') return `${Math.round(value).toLocaleString('en-GB')} req/s`;
  if (unit === 'KiB' && value >= 1024) return `${digits(value / 1024)} MiB`;
  return `${digits(value)} ${unit}`;
}

/** "3.2×", rounded down so that it never overstates. Null when the runs vary too much to give one number. */
export function formatRatio(m: Pick<Metric, 'ratio' | 'stable'>): string | null {
  if (!m.stable) return null;
  // The epsilon keeps an exact 6.1, stored as 6.0999…, from becoming 6.0.
  const floor = (scale: number) => Math.floor(m.ratio * scale + 1e-9) / scale;
  return m.ratio < 10 ? `${floor(10).toFixed(1)}×` : `${floor(1)}×`;
}

/** What to show instead of a multiplier, when formatRatio gives none. */
export function noRatio(m: Pick<Metric, 'tug' | 'docker'>): string {
  return m.tug.rounds.length < 2 || m.docker.rounds.length < 2 ? 'One round only' : 'Varies between runs';
}
