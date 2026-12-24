import data from '../data/benchmarks.json';
import type { Benchmarks, Metric } from './types';

export const benchmarks = data as Benchmarks;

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
  if (unit === 'ms') return value < 1000 ? `${Math.round(value)} ms` : `${digits(value / 1000)} s`;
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
