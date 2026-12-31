// Reads ../bench/runs/<run-id> and writes src/data/benchmarks.json, src/data/reruns.json and
// src/data/session.txt.
// Usage: node scripts/build-benchmarks.mjs [run-id]   (default: the latest full run)
//
// A run is the output directory of bench/suite/thorough.sh, with summary.json from
// bench/suite/summarize.py, plus meta.json and session.txt. A run whose meta.json says
// "partial": true repeated only some phases to check fixes. It never becomes the main run; the
// partial runs dated after the main run go to reruns.json instead.
import { existsSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { aggregate } from '../src/lib/aggregate.mjs';

const runs = new URL('../../bench/runs/', import.meta.url);
const read = (runId, name) => readFileSync(new URL(`${runId}/${name}`, runs), 'utf8');
const metaOf = (runId) => JSON.parse(read(runId, 'meta.json'));
const ids = readdirSync(runs)
  .filter((id) => existsSync(new URL(`${id}/meta.json`, runs)))
  .sort();
const isPartial = (runId) => metaOf(runId).partial === true;

const runId = process.argv[2] ?? ids.filter((id) => !isPartial(id)).at(-1);
if (isPartial(runId)) throw new Error(`run ${runId} is partial; give a full run`);

// One line per idle check; a round that waited for the machine has several. Keep the last, which
// is the one the round started after.
function conditionsOf(id) {
  const checks = read(id, 'conditions.jsonl').trim().split('\n').map((line) => JSON.parse(line));
  const byTag = new Map(checks.map((c) => [c.tag, c]));
  return [...byTag.values()].map(({ tag, cpuIdlePct, load1, at }) => {
    const [, kind, round] = /^(.+)-(\d+)$/.exec(tag);
    // thorough.sh measures tug first in odd rounds and Docker first in even ones.
    const order = Number(round) % 2 ? 'tug,docker' : 'docker,tug';
    return { kind, round: Number(round), order, cpuIdlePct, load1, startedAt: at };
  });
}

const build = (id, options) =>
  aggregate(JSON.parse(read(id, 'summary.json')), metaOf(id), conditionsOf(id), options);

const benchmarks = build(runId);
const reruns = ids.filter((id) => id > runId && isPartial(id)).map((id) => build(id, { partial: true }));

const data = new URL('../src/data/', import.meta.url);
writeFileSync(new URL('benchmarks.json', data), `${JSON.stringify(benchmarks, null, 2)}\n`);
writeFileSync(new URL('reruns.json', data), `${JSON.stringify(reruns, null, 2)}\n`);
writeFileSync(new URL('session.txt', data), read(runId, 'session.txt'));
console.log(`benchmarks.json: run ${runId}, ${benchmarks.metrics.length} metrics, ${benchmarks.conditions.length} rounds`);
for (const r of reruns) console.log(`reruns.json: run ${r.meta.runId}, ${r.metrics.length} metrics, ${r.conditions.length} rounds`);
