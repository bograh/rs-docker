// Runs `rsd --help` for every command and writes src/data/cli.json. Needs no daemon.
// Usage: node scripts/capture-cli.mjs [path-to-rsd]   (default: ../target/release/rsd)
import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { parseCommand, parseCommandList } from '../src/lib/cli-help.mjs';

const rsd = process.argv[2] ?? fileURLToPath(new URL('../../target/release/rsd', import.meta.url));
const help = (...args) => execFileSync(rsd, [...args, '--help'], { encoding: 'utf8', timeout: 10_000 });

const commands = parseCommandList(help()).map((name) => parseCommand(name, help(name)));
writeFileSync(new URL('../src/data/cli.json', import.meta.url), `${JSON.stringify(commands, null, 2)}\n`);
console.log(`cli.json: ${commands.length} commands`);
