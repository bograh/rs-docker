import session from '../data/session.txt?raw';

export const REPO = 'https://github.com/bograh/tug';

export const INSTALL = `curl -fsSL ${REPO}/releases/latest/download/install.sh | sh`;

export const INSTALL_WINDOWS = `irm ${REPO}/releases/latest/download/install.ps1 | iex`;

export const INSTALL_SOURCE = `git clone ${REPO}.git
cd tug
contrib/install.sh --add-user "$USER"`;

/** The recorded output of the command that starts with `command` in the benchmark run's terminal session. */
export function sessionStep(command: string): { command: string; output: string } {
  const step = session.split(/^\$ /m).find((s) => s.startsWith(command));
  if (!step) throw new Error(`no "${command}" in session.txt`);
  const [first = '', ...rest] = step.trimEnd().split('\n');
  return { command: first, output: rest.join('\n') };
}
