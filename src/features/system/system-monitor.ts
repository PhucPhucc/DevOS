import { type QueryClient } from '@tanstack/react-query';
import { AttentionPoll, type PollClock, pollClock } from '../../app/attention-poll';
import type { WindowAttention } from '../../app/window-attention';
import { normalizeIpcError, type IpcError } from '../../ipc/settings';
import { getSystemSnapshot, type SystemSnapshot } from '../../ipc/system';

const FOCUSED_INTERVAL_MS = 2_000;
const UNFOCUSED_INTERVAL_MS = 5_000;
const HISTORY_LIMIT = 60;

export const systemMonitorKey = ['system', 'monitor'] as const;

type TimedReading<T> = { reading: T; sampledAt: string };
type ReadyCpu = Extract<SystemSnapshot['cpu'], { status: 'ready' }>;
type ReadyMemory = Extract<SystemSnapshot['memory'], { status: 'ready' }>;

export type HistoryPoint = {
  sampledAt: string | null;
  cpuPercent: number | null;
  memoryPercent: number | null;
  gapBefore: boolean;
};

export type MonitorData = {
  active: boolean;
  fetching: boolean;
  awaitingFresh: boolean;
  snapshot: SystemSnapshot | null;
  failure: IpcError | null;
  cpu: TimedReading<ReadyCpu> | null;
  memory: TimedReading<ReadyMemory> | null;
  history: HistoryPoint[];
  now: number;
};

export const emptyMonitor: MonitorData = {
  active: false, fetching: false, awaitingFresh: false, snapshot: null, failure: null,
  cpu: null, memory: null, history: [], now: 0,
};

type Clock = PollClock & { now: () => number };
const clock: Clock = { ...pollClock, now: () => Date.now() };

export class SystemMonitor {
  private readonly poll: AttentionPoll;
  private gapBefore = false;

  constructor(
    private readonly client: QueryClient,
    private readonly read = getSystemSnapshot,
    private readonly time = clock,
  ) {
    this.poll = new AttentionPoll({
      interval: FOCUSED_INTERVAL_MS,
      sample: (isCurrent) => this.sample(isCurrent),
      onAttention: (active) => {
        if (!active) this.gapBefore = true;
        this.update((data) => ({ ...data, active, fetching: false, awaitingFresh: data.snapshot !== null }));
      },
    }, time);
  }

  setAttention = (mode: WindowAttention) => {
    if (mode === 'hidden') {
      this.poll.setActive(false);
      return;
    }
    this.poll.setInterval(mode === 'focused' ? FOCUSED_INTERVAL_MS : UNFOCUSED_INTERVAL_MS);
    this.poll.setActive(true);
  };

  refresh = () => {
    const data = this.client.getQueryData<MonitorData>(systemMonitorKey);
    if (data?.active && !data.fetching) this.update((current) => ({ ...current, fetching: true }));
    return this.poll.refresh();
  };

  private async sample(isCurrent: () => boolean) {
    try {
      const snapshot = await this.read();
      if (!isCurrent()) return false;

      const { cpu, memory, sampledAt } = snapshot;
      const isNew = this.client.getQueryData<MonitorData>(systemMonitorKey)?.snapshot?.sampledAt !== sampledAt;
      this.update((data) => ({
        ...data,
        fetching: false,
        awaitingFresh: !isNew && data.awaitingFresh,
        snapshot,
        failure: null,
        cpu: cpu.status === 'ready' ? { reading: cpu, sampledAt } : data.cpu,
        memory: memory.status === 'ready' ? { reading: memory, sampledAt } : data.memory,
        history: isNew ? appendPoint(data.history, {
          sampledAt,
          cpuPercent: cpu.usagePercent,
          memoryPercent: memory.status === 'ready' ? 100 * memory.usedBytes / memory.totalBytes : null,
          gapBefore: this.gapBefore,
        }) : data.history,
      }));
      if (isNew) this.gapBefore = false;
      return isNew;
    } catch (error) {
      if (!isCurrent()) return false;
      this.update((data) => ({
        ...data,
        fetching: false,
        failure: normalizeIpcError(error, 'DevOS could not complete the system sample.'),
        history: appendPoint(data.history, {
          sampledAt: null, cpuPercent: null, memoryPercent: null, gapBefore: true,
        }),
      }));
      return true;
    }
  }

  private update(update: (data: MonitorData) => MonitorData) {
    this.client.setQueryData<MonitorData>(systemMonitorKey, (data) => ({
      ...update(data ?? emptyMonitor),
      now: this.time.now(),
    }));
  }
}

function appendPoint(history: HistoryPoint[], point: HistoryPoint): HistoryPoint[] {
  return [...history.slice(-(HISTORY_LIMIT - 1)), point];
}
