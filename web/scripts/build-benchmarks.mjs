// Reads ../bench/runs/<run-id> and writes src/data/benchmarks.json and src/data/session.txt.
// Usage: node scripts/build-benchmarks.mjs [run-id]   (default: the latest run)
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { aggregate } from '../src/lib/aggregate.mjs';

const runs = new URL('../../bench/runs/', import.meta.url);
const runId = process.argv[2] ?? readdirSync(runs).sort().at(-1);
const dir = new URL(`${runId}/`, runs);
const read = (name) => readFileSync(new URL(name, dir), 'utf8');

const rounds = readdirSync(dir).flatMap((file) => {
  const match = /^(latency|memory|pull)-(\d+)\.json$/.exec(file);
  return match ? [{ kind: match[1], round: Number(match[2]), rows: JSON.parse(read(file)) }] : [];
});
const conditions = read('conditions.jsonl').trim().split('\n').map((line) => JSON.parse(line));
if (conditions.length !== rounds.length) {
  throw new Error(`${runId}: ${rounds.length} rounds but ${conditions.length} lines in conditions.jsonl`);
}

const out = new URL('../src/data/benchmarks.json', import.meta.url);
writeFileSync(out, `${JSON.stringify(aggregate(rounds, JSON.parse(read('meta.json')), conditions), null, 2)}\n`);
writeFileSync(new URL('../src/data/session.txt', import.meta.url), read('session.txt'));
console.log(`benchmarks.json: run ${runId}, ${rounds.length} rounds`);
