import { type QueryClient } from '@tanstack/react-query';
import { normalizeIpcError, type IpcError } from '../../ipc/settings';
import { getSystemSnapshot, type SystemSnapshot } from '../../ipc/system';

const INTERVAL_MS = 2_000;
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

type Clock = {
  elapsed: () => number;
  now: () => number;
  schedule: (task: () => void, delay: number) => () => void;
};

const clock: Clock = {
  elapsed: () => performance.now(),
  now: () => Date.now(),
  schedule(task, delay) {
    const timer = setTimeout(task, delay);
    return () => clearTimeout(timer);
  },
};

export class SystemMonitor {
  private active = false;
  private generation = 0;
  private cancelTimer: (() => void) | null = null;
  private nextSampleAt: number | null = null;
  private flight: Promise<void> | null = null;
  private gapBefore = false;

  constructor(
    private readonly client: QueryClient,
    private readonly read = getSystemSnapshot,
    private readonly time = clock,
  ) {}

  setActive(active: boolean) {
    if (this.active === active) return;
    this.active = active;
    this.generation++;
    this.cancelTimer?.();
    this.cancelTimer = null;
    this.nextSampleAt = null;
    if (!active) this.gapBefore = true;
    this.update((data) => ({ ...data, active, fetching: false, awaitingFresh: data.snapshot !== null }));
    if (active && !this.flight) this.schedule(0);
  }

  refresh = (): Promise<void> => {
    if (!this.active) return Promise.resolve();
    if (this.flight) return this.flight;

    this.cancelTimer?.();
    this.cancelTimer = null;
    const startedAt = this.time.elapsed();
    const generation = this.generation;
    this.update((data) => ({ ...data, fetching: true }));

    this.flight = this.sample(generation).then((isNew) => {
      this.flight = null;
      if (this.active) {
        const now = this.time.elapsed();
        if (this.generation !== generation) {
          this.nextSampleAt = now;
        } else if (isNew || this.nextSampleAt === null || this.nextSampleAt <= now) {
          this.nextSampleAt = startedAt + INTERVAL_MS;
        }
        this.schedule(Math.max(0, this.nextSampleAt - now));
      }
    });
    return this.flight;
  };

  private schedule(delay: number) {
    this.cancelTimer?.();
    this.cancelTimer = this.time.schedule(() => {
      this.cancelTimer = null;
      void this.refresh();
    }, delay);
  }

  private async sample(generation: number) {
    try {
      const snapshot = await this.read();
      if (generation !== this.generation) return false;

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
      if (generation !== this.generation) return false;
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

export function bindSystemAttention(
  monitor: SystemMonitor, page: Document = document, window: Window = page.defaultView!,
) {
  const pause = () => monitor.setActive(false);
  const sync = () => monitor.setActive(page.visibilityState === 'visible' && page.hasFocus());
  page.addEventListener('visibilitychange', sync);
  window.addEventListener('focus', sync);
  window.addEventListener('blur', pause);
  window.addEventListener('pagehide', pause);
  window.addEventListener('pageshow', sync);
  sync();
  return () => {
    page.removeEventListener('visibilitychange', sync);
    window.removeEventListener('focus', sync);
    window.removeEventListener('blur', pause);
    window.removeEventListener('pagehide', pause);
    window.removeEventListener('pageshow', sync);
    pause();
  };
}
