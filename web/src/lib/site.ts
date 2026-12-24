import session from '../data/session.txt?raw';

export const REPO = 'https://github.com/bograh/rs-docker';

export const INSTALL = `git clone ${REPO}.git
cd rs-docker
contrib/install.sh --add-user "$USER"`;

/** The recorded output of the command that starts with `command` in the benchmark run's terminal session. */
export function sessionStep(command: string): { command: string; output: string } {
  const step = session.split(/^\$ /m).find((s) => s.startsWith(command));
  if (!step) throw new Error(`no "${command}" in session.txt`);
  const [first = '', ...rest] = step.trimEnd().split('\n');
  return { command: first, output: rest.join('\n') };
}
