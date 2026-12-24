// Checks the built site in dist/. Run `npm run build` first; `npm run check` does both.
import { existsSync, readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import cli from '../src/data/cli.json';
import { benchmarks, formatRatio, formatValue, metric } from '../src/lib/format';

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
    const { rsd, docker, unit } = metric('start-bridge-p50');
    for (const { median } of [rsd, docker]) expect(race).toContain(formatValue(median, unit));
  });

  it('gives a multiplier only for stable metrics', () => {
    const verdicts = Object.values(html).flatMap((page) => [
      ...page.matchAll(/data-verdict="([^"]+)"[^>]*>([^<]*)</g),
    ]);
    expect(new Set(verdicts.map((v) => v[1]))).toEqual(new Set(benchmarks.metrics.map((m) => m.id)));
    for (const [, id = '', shown = ''] of verdicts) {
      const m = metric(id);
      const ratio = formatRatio(m);
      if (ratio === null) expect(shown, id).toBe('Varies between runs');
      else if (m.ratio < 1) expect(shown, id).toMatch(/^Docker (is )?faster$/);
      else expect(shown.split(' ')[0], id).toBe(ratio);
    }
  });

  // These sentences are written by hand. If new data breaks one, rewrite the sentence.
  it('still supports the hand-written conclusions', () => {
    const page = text(html['/docs/benchmarks']);
    const claims: [string, boolean][] = [
      ['rsd was ahead in every round', metric('logs-read').rsd.rounds.every((r, i) => r > metric('logs-read').docker.rounds[i]!)],
      ['Docker was faster at pulling nginx', metric('pull-nginx').stable && metric('pull-nginx').ratio < 1],
      ['python varied too much to call', !metric('pull-python').stable],
      ['Missed with bridge networking', metric('start-bridge-p50').ratio < 5],
      ['Met without a network', metric('start-none-p50').ratio >= 5],
      ['Narrowly missed', metric('idle-rss').rsd.median * 1.048576 > 10 && metric('idle-rss').rsd.median * 1.048576 < 11],
    ];
    for (const [sentence, holds] of claims) {
      expect(page, sentence).toContain(sentence);
      expect(holds, sentence).toBe(true);
    }
  });
});
