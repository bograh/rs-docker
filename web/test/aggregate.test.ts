import { describe, expect, it } from 'vitest';
import { NAMED, median, summarize, aggregate } from '../src/lib/aggregate.mjs';
import type { Meta } from '../src/lib/types';

const meta = {} as Meta;
type Better = 'lower' | 'higher' | 'info';
const series = (values: number[]) => ({ median: median(values), min: Math.min(...values), max: Math.max(...values), rounds: values.length, values });

/** A summary with every named metric, each with these per-round values. */
function summary(tug: number[], docker: number[], better: Better = 'lower') {
  const sections = new Map<string, { metric: string; unit: string; better: Better; tug: ReturnType<typeof series>; docker: ReturnType<typeof series> }[]>();
  for (const n of NAMED) {
    const rows = sections.get(n.section) ?? [];
    rows.push({ metric: n.metric, unit: 'ms', better, tug: series(tug), docker: series(docker) });
    sections.set(n.section, rows);
  }
  return [...sections].map(([section, rows]) => ({ section, rows }));
}

describe('median', () => {
  it('takes the middle of an odd count and the mean of the middle two of an even count', () => {
    expect(median([9, 1, 5])).toBe(5);
    expect(median([10, 9, 1, 5])).toBe(7);
  });
});

describe('summarize', () => {
  it('keeps the rounds in order with their median and range', () => {
    expect(summarize([3, 1, 2])).toEqual({ median: 2, min: 1, max: 3, rounds: [3, 1, 2] });
  });
});

describe('aggregate', () => {
  const byId = (s: ReturnType<typeof summary>) => new Map(aggregate(s, meta, []).metrics.map((m) => [m.id, m]));

  it('gives how many times better tug is, whichever direction is better', () => {
    expect(byId(summary([10, 10], [40, 40])).get('start-bridge-p50')?.ratio).toBe(4);
    expect(byId(summary([10, 10], [40, 40], 'higher')).get('logs-read')?.ratio).toBe(0.25);
  });

  it('is stable up to a spread of exactly 1.5 on both engines, and never with one round', () => {
    const stable = (docker: number[]) => byId(summary([10, 10], docker)).get('idle-rss')?.stable;
    expect(stable([100, 150])).toBe(true);
    expect(stable([100, 151])).toBe(false);
    expect(byId(summary([10], [100])).get('idle-rss')?.stable).toBe(false);
  });

  it('names a named metric that the summary lacks', () => {
    const s = summary([1, 1], [2, 2]);
    s[0]!.rows.shift();
    expect(() => aggregate(s, meta, [])).toThrow(/the summary has no/);
  });

  it('publishes other rows of known sections under made-up ids, and skips info rows and unknown sections', () => {
    const s = summary([1, 1], [2, 2]);
    s.push({ section: 'Disk use', rows: [{ metric: 'Storage, 6 images', unit: 'MiB', better: 'lower' as Better, tug: series([1, 1]), docker: series([2, 2]) }] });
    s.push({ section: 'Something else', rows: [{ metric: 'x', unit: 'ms', better: 'lower' as Better, tug: series([1, 1]), docker: series([2, 2]) }] });
    s[0]!.rows.push({ metric: 'bytes', unit: '', better: 'info' as Better, tug: series([1, 1]), docker: series([1, 1]) });
    const metrics = byId(s);
    expect(metrics.get('disk-storage-6-images')?.label).toBe('Storage, 6 images');
    expect([...metrics.keys()].some((id) => id.endsWith('-x') || id.endsWith('-bytes'))).toBe(false);
  });
});
