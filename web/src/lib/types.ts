export type Series = { median: number; min: number; max: number; rounds: number[] };

export type Metric = {
  id: string;
  group: 'startup' | 'memory' | 'logs' | 'pull';
  label: string;
  unit: string;
  lowerIsBetter: boolean;
  rsd: Series;
  docker: Series;
  /** How many times better rsd is. Below 1, Docker is better. */
  ratio: number;
  /** Whether both engines stayed within the allowed spread, so a multiplier may be shown. */
  stable: boolean;
};

export type Condition = {
  kind: 'latency' | 'memory' | 'pull';
  round: number;
  order: string;
  cpuIdlePct: number;
  load1: number;
  startedAt: string;
};

export type Meta = {
  runId: string;
  date: string;
  cpu: string;
  threads: number;
  memoryGiB: number;
  kernel: string;
  os: string;
  versions: { rsd: string; docker: string; containerd: string; runc: string };
  commit: string;
  dockerOtherContainers: number;
};

export type Benchmarks = { meta: Meta; conditions: Condition[]; metrics: Metric[] };

export type Row = {
  scenario: string;
  metric: string;
  unit: string;
  values: { rsd?: number | null; docker?: number | null };
};

export type Round = { kind: string; round: number; rows: Row[] };

export type CliCommand = {
  name: string;
  about: string;
  usage: string;
  args: { name: string; help: string }[];
  options: { flags: string; help: string }[];
};
