// Checks the built site in dist/. Run `npm run build` first; `npm run check` does both.
import { existsSync, readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import cli from '../src/data/cli.json';
import { benchmarks, formatRatio, formatValue, metric, noRatio, rerunMetric } from '../src/lib/format';

const PAGES = { '/': 'index.html', '/docs': 'docs/index.html', '/docs/benchmarks': 'docs/benchmarks/index.html', '/404': '404.html' };
const dist = new URL('../dist/', import.meta.url);
const html = Object.fromEntries(
  Object.entries(PAGES).map(([path, file]) => [path, readFileSync(new URL(file, dist), 'utf8')]),
) as Record<keyof typeof PAGES, string>;
const ids = (page: string) => new Set([...page.matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]));
/** Visible text, with tags removed and nothing put in their place. */
const text = (page: string) =>
  page.replace(/<(script|style)[\s\S]*?<\/\1>/g, '').replace(/<[^>]+>/g, '').replace(/\s+/g, ' ');

describe.each(Object.entries(html))('%s', (path, page) => {
  it('has one h1, a title and a description', () => {
    expect(page.match(/<h1[\s>]/g)).toHaveLength(1);
    expect(page).toMatch(/<title>[^<]+<\/title>/);
    expect(page).toMatch(/<meta name="description" content="[^"]+"/);
  });

  it('links only to pages, files and anchors that exist', () => {
    for (const [, href = ''] of page.matchAll(/\shref="([^"]+)"/g)) {
      if (/^https?:/.test(href)) continue;
      const [target = '', anchor] = href.split('#');
      const linked = target === '' ? page : html[target as keyof typeof PAGES];
      if (linked === undefined) {
        expect(existsSync(new URL(`.${target}`, dist)), `${path} links to ${href}`).toBe(true);
      } else if (anchor) {
        expect(ids(linked).has(anchor), `${path} links to ${href}`).toBe(true);
      }
    }
  });

  it('keeps the space between a word and inline code or a link', () => {
    expect(page.match(/[a-z,.:](?:<(?:code|a|strong)[\s>])/gi) ?? []).toEqual([]);
    expect(page.match(/<\/(?:code|a|strong)>[a-z]/gi) ?? []).toEqual([]);
  });
});

describe('docs', () => {
  it('covers every command', () => {
    expect(cli.length).toBeGreaterThan(0);
    for (const { name } of cli) expect(ids(html['/docs']).has(`cli-${name}`), name).toBe(true);
  });
});

describe('benchmark claims', () => {
  it('keeps figures out of the headline and shows the measured times on the chart', () => {
    expect(text(/<h1[\s\S]*?<\/h1>/.exec(html['/'])?.[0] ?? '')).toMatch(/^\D+$/);
    const race = text(/<figure class="race"[\s\S]*?<\/figure>/.exec(html['/'])?.[0] ?? '');
    const { tug, docker, unit } = metric('start-bridge-p50');
    for (const { median } of [tug, docker]) expect(race).toContain(formatValue(median, unit));
  });

  it('gives a multiplier only for stable metrics', () => {
    const verdicts = Object.values(html).flatMap((page) => [
      ...page.matchAll(/data-verdict="([^"]+)"[^>]*>([^<]*)</g),
    ]);
    expect(new Set(verdicts.map((v) => v[1]))).toEqual(new Set(benchmarks.metrics.map((m) => m.id)));
    for (const [, id = '', shown = ''] of verdicts) {
      const m = metric(id);
      const ratio = formatRatio(m);
      if (ratio === null) expect(shown, id).toBe(noRatio(m));
      else if (m.ratio < 1) expect(shown, id).toMatch(/^Docker (is faster|uses less|ahead)$/);
      else expect(shown.split(' ')[0], id).toBe(ratio);
    }
  });

  it('gives a multiplier only for stable metrics in re-run tables', () => {
    const verdicts = [...html['/docs/benchmarks'].matchAll(/data-rerun-verdict="([^"/]+)\/([^"]+)"[^>]*>([^<]*)</g)];
    expect(verdicts.length).toBeGreaterThan(0);
    for (const [, runId = '', id = '', shown = ''] of verdicts) {
      const m = rerunMetric(runId, id);
      const ratio = formatRatio(m);
      if (ratio === null) expect(shown, id).toBe(noRatio(m));
      else expect(shown.split(' ')[0], id).toBe(ratio);
    }
  });

  // These sentences are written by hand. If new data breaks one, rewrite the sentence.
  const group = (...groups: string[]) => benchmarks.metrics.filter((m) => groups.includes(m.group));
  const spread = (values: number[]) => Math.max(...values) / Math.min(...values);
  const fixed = (id: string) => rerunMetric('2026-12-31', id);

  it('still supports the hand-written conclusions', () => {
    const page = text(html['/docs/benchmarks']);
    const beats = (id: string) => metric(id).tug.max < metric(id).docker.min;
    const claims: [string, boolean][] = [
      ['in about a millisecond', ['ops-ps-1-container', 'ops-exec', 'ops-logs-1-000-lines'].every((id) => metric(id).tug.median < 1.5)],
      // "Close": no stable multiplier of 1.2× or more either way on the container's own address.
      ['Network throughput was close except through published ports on 127.0.0.1', group('network').filter((m) => m.label.endsWith('to the container\'s IP')).every((m) => !m.stable || Math.abs(Math.log(m.ratio)) < Math.log(1.2))],
      ['so most rows give no multiplier', group('network').filter((m) => !m.stable).length > group('network').length / 2],
      ['took over a second', metric('http-99th-percentile-latency-published-port-on-127-0-0-1').tug.max > 1000],
      ['Memory per container stayed the same from 10 to 200 containers', spread(group('scale').filter((m) => m.label.startsWith('Engine RSS per container')).map((m) => m.tug.median)) < 1.1],
      ['The size of the image makes no real difference', spread(group('images').map((m) => m.tug.median)) < 1.2],
      ['and kept it', metric('idle-rss-used').tug.max / metric('idle-rss-used').tug.min < 1.05],
      ['The memory went back only when tugd restarted', metric('idle-rss').tug.median * 5 < metric('idle-rss-used').tug.median],
      ['That is fixed', fixed('idle-rss-used').tug.median * 5 < metric('idle-rss-used').tug.median],
      ['MB and still above the target', fixed('idle-rss-used').tug.median * 1.048576 >= 10],
      ['Docker’s own times were slower than on', fixed('start-bridge-p50').docker.median > metric('start-bridge-p50').docker.median],
      ['In two of the three processor rounds, both engines used more than twice the machine’s processor time of the third', ['cpu-bridge', 'cpu-none'].every((id) => (['tug', 'docker'] as const).every((e) => {
        const [a = 0, b = 0, c = 0] = fixed(id)[e].rounds;
        return a / c > 2 && b / c > 2;
      }))],
      ['Hashing 1 GiB takes the same time on both engines', metric('workload-sha-256-of-1-gib').ratio < 1.05],
      ['Narrowly missed with bridge networking', metric('start-bridge-p50').ratio < 5 && metric('start-bridge-p50').ratio >= 4.5],
      ['too wide to give one multiplier', !metric('start-none-p50').stable],
      ['Met when freshly started', metric('idle-rss').tug.median * 1.048576 < 10],
      ['Missed after heavy log reads', metric('idle-rss-used').tug.median * 1.048576 >= 10],
      ['Missed: 1', metric('shim-rss').tug.median >= 1000],
      ['tug was faster in every round, for all four images', group('pull').length === 4 && group('pull').every((m) => beats(m.id))],
      ['in five rounds', group('network', 'http').every((m) => m.tug.rounds.length === 5)],
    ];
    for (const [sentence, holds] of claims) {
      expect(page, sentence).toContain(sentence);
      expect(holds, sentence).toBe(true);
    }
  });
});
