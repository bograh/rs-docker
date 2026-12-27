import { describe, expect, it } from 'vitest';
import { parseCommand, parseCommandList } from '../src/lib/cli-help.mjs';

const TOP = `A small Docker-like container engine client

Usage: tug <COMMAND>

Commands:
  pull     Pull an image from a registry
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
`;

const RUN = `Create and start a container, streaming its output

Usage: tug run [OPTIONS] <IMAGE> [CMD]...

Arguments:
  <IMAGE>   
  [CMD]...  Command and arguments

Options:
  -d, --detach                   Run in the background and print the container ID
      --network <NETWORK>        Network mode: bridge [possible values: none, host, bridge]
  -p, --publish <PUBLISH>        Publish a port (\`[hostip:]hostport:containerport[/tcp|udp]\`), repeatable
      --help                     Print help (\`-h\` is \`--hostname\`)
`;

describe('parseCommandList', () => {
  it('lists commands without help', () => {
    expect(parseCommandList(TOP)).toEqual(['pull']);
  });
});

describe('parseCommand', () => {
  const run = parseCommand('run', RUN);

  it('reads the summary and usage', () => {
    expect(run.about).toBe('Create and start a container, streaming its output');
    expect(run.usage).toBe('tug run [OPTIONS] <IMAGE> [CMD]...');
  });

  it('keeps arguments that have no description', () => {
    expect(run.args).toEqual([
      { name: '<IMAGE>', help: '' },
      { name: '[CMD]...', help: 'Command and arguments' },
    ]);
  });

  it('reads options and leaves out --help', () => {
    expect(run.options.map((o) => o.flags)).toEqual(['-d, --detach', '--network <NETWORK>', '-p, --publish <PUBLISH>']);
    expect(run.options[2]?.help).toBe('Publish a port (`[hostip:]hostport:containerport[/tcp|udp]`), repeatable');
  });
});
