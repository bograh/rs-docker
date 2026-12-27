/** Parses clap's plain-text `--help` output. */

/** The indented lines under a heading such as `Options:`. @param {string} help @param {string} heading */
function section(help, heading) {
  const lines = help.split('\n');
  const start = lines.indexOf(`${heading}:`);
  if (start < 0) return [];
  const rest = lines.slice(start + 1);
  const end = rest.findIndex((line) => line.trim() === '');
  return end < 0 ? rest : rest.slice(0, end);
}

/** Splits `  name   description`; the description may be missing. @param {string} line */
function columns(line) {
  const [, name = '', text = ''] = /^(.+?)(?:\s{2,}(.*))?$/.exec(line.trim()) ?? [];
  return { name, text };
}

/** @param {string} help output of `tug --help` */
export function parseCommandList(help) {
  return section(help, 'Commands')
    .map((line) => columns(line).name)
    .filter((name) => name !== 'help');
}

/** @param {string} name @param {string} help output of `tug <name> --help` @returns {import('./types').CliCommand} */
export function parseCommand(name, help) {
  const usage = /^Usage: (.*)$/m.exec(help)?.[1];
  if (!usage) throw new Error(`no usage line in the help of ${name}`);
  return {
    name,
    about: help.split('\n')[0],
    usage,
    args: section(help, 'Arguments').map(columns).map(({ name, text }) => ({ name, help: text })),
    options: section(help, 'Options')
      .map(columns)
      .filter(({ name }) => !name.includes('--help'))
      .map(({ name, text }) => ({ flags: name, help: text })),
  };
}
