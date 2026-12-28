// Reads ../bench/runs/<run-id> and writes src/data/benchmarks.json and src/data/session.txt.
// Usage: node scripts/build-benchmarks.mjs [run-id]   (default: the latest run)
//
// A run is the output directory of bench/suite/thorough.sh, with summary.json from
// bench/suite/summarize.py, plus meta.json and session.txt.
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { aggregate } from '../src/lib/aggregate.mjs';

const runs = new URL('../../bench/runs/', import.meta.url);
const runId = process.argv[2] ?? readdirSync(runs).sort().at(-1);
const dir = new URL(`${runId}/`, runs);
const read = (name) => readFileSync(new URL(name, dir), 'utf8');

// One line per idle check; a round that waited for the machine has several. Keep the last, which
// is the one the round started after.
const checks = read('conditions.jsonl').trim().split('\n').map((line) => JSON.parse(line));
const byTag = new Map(checks.map((c) => [c.tag, c]));
const conditions = [...byTag.values()].map(({ tag, cpuIdlePct, load1, at }) => {
  const [, kind, round] = /^(.+)-(\d+)$/.exec(tag);
  // thorough.sh measures tug first in odd rounds and Docker first in even ones.
  const order = Number(round) % 2 ? 'tug,docker' : 'docker,tug';
  return { kind, round: Number(round), order, cpuIdlePct, load1, startedAt: at };
});

const benchmarks = aggregate(JSON.parse(read('summary.json')), JSON.parse(read('meta.json')), conditions);
const out = new URL('../src/data/benchmarks.json', import.meta.url);
writeFileSync(out, `${JSON.stringify(benchmarks, null, 2)}\n`);
writeFileSync(new URL('../src/data/session.txt', import.meta.url), read('session.txt'));
console.log(`benchmarks.json: run ${runId}, ${benchmarks.metrics.length} metrics, ${conditions.length} rounds`);
