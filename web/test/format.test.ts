import { describe, expect, it } from 'vitest';
import { formatRatio, formatValue, metric } from '../src/lib/format';
import type { Metric } from '../src/lib/types';

const withRatio = (ratio: number, stable = true) => ({ ratio, stable }) as Metric;

describe('formatRatio', () => {
  it('rounds down, never up', () => {
    expect(formatRatio(withRatio(6.19))).toBe('6.1×');
    expect(formatRatio(withRatio(23.9))).toBe('23×');
    expect(formatRatio(withRatio(9.99))).toBe('9.9×');
    expect(formatRatio(withRatio(6.1))).toBe('6.1×');
  });

  it('gives nothing for a metric that varies too much', () => {
    expect(formatRatio(withRatio(6, false))).toBeNull();
  });
});

describe('formatValue', () => {
  it('moves to the larger unit where that reads better', () => {
    expect(formatValue(1843.9, 'ms')).toBe('1.84 s');
    expect(formatValue(112.15, 'ms')).toBe('112 ms');
    expect(formatValue(1315, 'KiB')).toBe('1.28 MiB');
    expect(formatValue(11472, 'KiB')).toBe('11.2 MiB');
  });

  it('keeps about three significant digits', () => {
    expect(formatValue(174.77, 'MiB')).toBe('175 MiB');
    expect(formatValue(10, 'MiB')).toBe('10.0 MiB');
    expect(formatValue(3.42, 's')).toBe('3.42 s');
    expect(formatValue(8.37, 'ms')).toBe('8.4 ms');
    expect(formatValue(0.552, 'ms')).toBe('0.55 ms');
    expect(formatValue(132334, 'req/s')).toBe('132,334 req/s');
  });
});

describe('metric', () => {
  it('throws on an unknown id', () => {
    expect(() => metric('nope')).toThrow(/nope/);
  });
});
