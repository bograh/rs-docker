import { describe, expect, it } from 'vitest';
import { METRICS, median, summarize, aggregate } from '../src/lib/aggregate.mjs';
import type { Meta, Round } from '../src/lib/types';

const meta = {} as Meta;

/** One round of every kind, where each metric has the given values. */
function rounds(tug: number | null, docker: number | null, round = 1): Round[] {
  return ['latency', 'memory', 'pull'].map((kind) => ({
    kind,
    round,
    rows: METRICS.filter((m) => m.kind === kind).map((m) => ({
      scenario: m.scenario,
      metric: m.metric,
      unit: m.unit,
      values: { tug, docker },
    })),
  }));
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
  const byId = (r: Round[]) => new Map(aggregate(r, meta, []).metrics.map((m) => [m.id, m]));

  it('gives how many times better tug is, whichever direction is better', () => {
    const metrics = byId(rounds(10, 40));
    expect(metrics.get('start-bridge-p50')?.ratio).toBe(4);
    expect(metrics.get('logs-read')?.ratio).toBe(0.25);
  });

  it('is stable up to a spread of exactly 1.5 on both engines', () => {
    const stable = (docker: number) => byId([...rounds(10, 100), ...rounds(10, docker, 2)]).get('idle-rss')?.stable;
    expect(stable(150)).toBe(true);
    expect(stable(151)).toBe(false);
  });

  it('names the round and metric when a value is null or a row is missing', () => {
    expect(() => aggregate([...rounds(1, 1), ...rounds(1, null, 2)], meta, [])).toThrow(/latency-2.*bridge net.*docker/);
    const missing = rounds(1, 1);
    missing[1]!.rows = [];
    expect(() => aggregate(missing, meta, [])).toThrow(/memory-1.*daemon RSS/);
  });

  it('refuses a kind with no rounds', () => {
    expect(() => aggregate(rounds(1, 1).slice(0, 2), meta, [])).toThrow(/no pull rounds/);
  });
});
