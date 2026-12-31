export type Series = { median: number; min: number; max: number; rounds: number[] };

export type Metric = {
  id: string;
  group: string;
  label: string;
  unit: string;
  lowerIsBetter: boolean;
  tug: Series;
  docker: Series;
  /** How many times better tug is. Below 1, Docker is better. */
  ratio: number;
  /** Whether both engines stayed within the allowed spread, so a multiplier may be shown. */
  stable: boolean;
};

export type Condition = {
  /** The suite phase, such as latency, memory, pull or network. */
  kind: string;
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
  /** What kind of machine: a laptop, a virtual machine and so on. */
  machine: string;
  versions: { tug: string; docker: string; containerd: string; runc: string };
  commit: string;
  dockerOtherContainers: number;
  /** Set on a run that repeated only some phases of the suite, to check fixes. */
  partial?: boolean;
  /** The suite phases a partial run repeated. */
  phases?: string[];
};

export type Benchmarks = { meta: Meta; conditions: Condition[]; metrics: Metric[] };

export type Row = {
  scenario: string;
  metric: string;
  unit: string;
  values: { tug?: number | null; docker?: number | null };
};

export type Round = { kind: string; round: number; rows: Row[] };

export type CliCommand = {
  name: string;
  about: string;
  usage: string;
  args: { name: string; help: string }[];
  options: { flags: string; help: string }[];
};
