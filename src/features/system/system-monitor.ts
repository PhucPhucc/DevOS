import { type QueryClient } from '@tanstack/react-query';
import { AttentionPoll, type PollClock, pollClock } from '../../app/attention-poll';
import type { WindowAttention } from '../../app/window-attention';
import { normalizeIpcError, type IpcError, type MonitoringInterval, type MonitoringMode } from '../../ipc/settings';
import {
  getSystemSnapshot,
  readSystemMonitor,
  setSystemMonitoring,
  setSystemGpuSelection,
  type DiskIoMetric,
  type LoadAverageMetric,
  type NetworkInterface,
  type NetworkMetric,
  type StorageMetric,
  type SwapMetric,
  type SystemSnapshot,
  type ThermalsMetric,
} from '../../ipc/system';
import { emptyGpu, recordGpu, type GpuMonitorData } from './gpu-readings';

const FOCUSED_INTERVAL_MS = 2_000;
const UNFOCUSED_INTERVAL_MS = 5_000;
const HISTORY_LIMIT = 60;

export const systemMonitorKey = ['system', 'monitor'] as const;

export type TimedReading<T> = { reading: T; sampledAt: string };
export type ReadyCpu = Extract<SystemSnapshot['cpu'], { status: 'ready' }>;
export type ReadyMemory = Extract<SystemSnapshot['memory'], { status: 'ready' }>;
export type VerifiedSwap = Extract<SwapMetric, { status: 'ready' | 'notConfigured' }>;
export type ReadyLoadAverage = Extract<LoadAverageMetric, { status: 'ready' }>;
export type ReadyStorage = Extract<StorageMetric, { status: 'ready' }>;
export type ReadyDiskIo = Extract<DiskIoMetric, { status: 'ready' }>;
export type ReadyNetwork = Extract<NetworkMetric, { status: 'ready' }>;
export type ReadyThermals = Extract<ThermalsMetric, { status: 'ready' }>;

export type HistoryPoint = {
  sampledAt: string | null;
  cpuPercent: number | null;
  memoryPercent: number | null;
  gapBefore: boolean;
  network?: NetworkHistory;
};

export type NetworkRates = readonly [rx: number, tx: number];
type NetworkHistory = {
  total: NetworkRates | null;
  members: string;
  interfaces: Record<string, NetworkRates>;
};

export type MonitorData = {
  active: boolean;
  cadence: string;
  fetching: boolean;
  awaitingFresh: boolean;
  snapshot: SystemSnapshot | null;
  failure: IpcError | null;
  cpu: TimedReading<ReadyCpu> | null;
  memory: TimedReading<ReadyMemory> | null;
  swap: TimedReading<VerifiedSwap> | null;
  loadAverage: TimedReading<ReadyLoadAverage> | null;
  storage: TimedReading<ReadyStorage> | null;
  diskIo: TimedReading<ReadyDiskIo> | null;
  network: TimedReading<ReadyNetwork> | null;
  networkInterfaces: TimedReading<NetworkInterface[]> | null;
  thermals: TimedReading<ReadyThermals> | null;
  gpu: GpuMonitorData;
  history: HistoryPoint[];
  now: number;
};

export const emptyMonitor: MonitorData = {
  active: false,
  cadence: 'Paused',
  fetching: false,
  awaitingFresh: false,
  snapshot: null,
  failure: null,
  cpu: null,
  memory: null,
  swap: null,
  loadAverage: null,
  storage: null,
  diskIo: null,
  network: null,
  networkInterfaces: null,
  thermals: null,
  gpu: emptyGpu,
  history: [],
  now: 0,
};

type Clock = PollClock & { now: () => number };
const clock: Clock = { ...pollClock, now: () => Date.now() };

export class SystemMonitor {
  private readonly poll: AttentionPoll;
  private gapBefore = false;
  private requested = true;
  private attention: WindowAttention = 'hidden';
  private mode: MonitoringMode = 'adaptive';
  private interval: MonitoringInterval = FOCUSED_INTERVAL_MS;
  private nativeInterval: MonitoringInterval | null = null;
  private nativeReady = false;
  private configuring = false;
  private transition = Promise.resolve();
  private revision = 0;
  private sequence: number | null = null;
  private manual = false;
  private gpuSelectedAt: number | null = null;
  private gpuArmed = false;
  private gpuRevision = 0;
  private gpuTransition = Promise.resolve();
  private gpuGap = true;

  constructor(
    private readonly client: QueryClient,
    private readonly read = getSystemSnapshot,
    private readonly time = clock,
    private readonly native: {
      configure: typeof setSystemMonitoring;
      read: typeof readSystemMonitor;
      selectGpu?: typeof setSystemGpuSelection;
    } = { configure: setSystemMonitoring, read: readSystemMonitor, selectGpu: setSystemGpuSelection },
  ) {
    this.poll = new AttentionPoll({
      interval: FOCUSED_INTERVAL_MS,
      sample: (isCurrent) => this.sample(isCurrent),
      onAttention: (active) => {
        if (!active && !this.nativeReady) {
          this.gapBefore = true;
          this.gpuGap = true;
        }
        this.update((data) => ({
          ...data, active: active || this.nativeReady, fetching: false,
          awaitingFresh: data.snapshot !== null && (!this.nativeReady || active),
          gpu: !active && !this.nativeReady ? { ...data.gpu, awaitingFresh: true } : data.gpu,
        }));
      },
    }, time);
  }

  setAttention = (mode: WindowAttention) => {
    this.attention = mode;
    this.sync();
  };

  setRequested(requested: boolean) {
    this.requested = requested;
    if (!requested) this.setGpuSelected(false);
    this.sync();
  }

  setGpuSelected = (selected: boolean) => {
    if (selected === (this.gpuSelectedAt !== null)) return;
    this.gpuSelectedAt = selected ? this.time.now() : null;
    this.gpuGap = true;
    this.syncGpuDemand();
  };

  private syncGpuDemand() {
    const selected = this.requested && this.gpuSelectedAt !== null
      && (this.attention !== 'hidden' || (this.mode === 'continuous' && this.nativeInterval !== null && this.gpuArmed));
    if (selected === this.gpuArmed) return;
    this.gpuArmed = selected;
    const revision = ++this.gpuRevision;
    this.update((data) => ({ ...data, gpu: { ...data.gpu, awaitingFresh: true, failure: null } }));
    this.gpuTransition = this.gpuTransition.then(async () => {
      if (selected && this.gpuRevision !== revision) return;
      try {
        await this.native.selectGpu?.(selected);
        if (selected && this.gpuRevision === revision) void this.poll.refresh();
      } catch (error) {
        if (selected && this.gpuRevision === revision) {
          const failure = normalizeIpcError(error, 'DevOS could not start GPU monitoring.').message;
          this.update((data) => ({ ...data, gpu: { ...data.gpu, failure } }));
        }
      }
    });
  }

  setPreferences(mode: MonitoringMode, interval: MonitoringInterval) {
    this.mode = mode;
    this.interval = interval;
    this.sync();
  }

  private sync() {
    const visible = this.requested && this.attention !== 'hidden';
    const desired = this.requested && this.mode === 'continuous' && (visible || this.nativeInterval !== null)
      ? this.interval : null;
    if (desired !== this.nativeInterval) {
      this.nativeInterval = desired;
      const wasReady = this.nativeReady;
      this.nativeReady = false;
      this.configuring = true;
      if (desired === null || !wasReady) this.sequence = null;
      this.poll.setActive(false);
      const revision = ++this.revision;
      this.transition = this.transition.then(async () => {
        try {
          await this.native.configure(desired !== null);
          if (this.revision !== revision) return;
          this.configuring = false;
          this.nativeReady = desired !== null;
          this.syncPoll();
        } catch (error) {
          if (this.revision === revision) {
            this.configuring = false;
            this.nativeInterval = null;
            this.recordFailure(error);
            this.syncPoll();
          }
        }
      });
    }
    this.syncPoll();
  }

  private syncPoll() {
    this.syncGpuDemand();
    const visible = this.requested && this.attention !== 'hidden';
    const continuous = this.mode === 'continuous';
    const interval = !continuous && this.attention === 'unfocused'
      ? Math.max(this.interval, UNFOCUSED_INTERVAL_MS) : this.interval;
    const active = !this.configuring && (continuous ? this.nativeReady : visible);
    this.poll.setInterval(interval);
    this.poll.setActive(active && visible);
    const cadence = active
      ? `${continuous ? 'Continuous' : this.attention === 'focused' ? 'Adaptive' : 'Adaptive · Unfocused'} · ${interval / 1_000}s`
      : 'Paused';
    const data = this.client.getQueryData<MonitorData>(systemMonitorKey);
    if (data?.cadence !== cadence || data.active !== active) {
      this.update((data) => ({ ...data, active, cadence }));
    }
  }

  refresh = () => {
    const data = this.client.getQueryData<MonitorData>(systemMonitorKey);
    if (data?.active && !data.fetching) this.update((current) => ({ ...current, fetching: true }));
    this.manual = true;
    const pending = this.poll.refresh();
    this.manual = false;
    return pending;
  };

  private async sample(isCurrent: () => boolean) {
    try {
      if (this.nativeReady) {
        const samples = await this.native.read(this.manual, this.sequence);
        if (!isCurrent()) return false;
        let received = false;
        for (const { sequence, snapshot } of samples) {
          if (this.sequence !== null && sequence <= this.sequence) continue;
          if (this.sequence !== null && sequence > this.sequence + 1) this.gapBefore = true;
          this.sequence = sequence;
          received = true;
          if (snapshot) this.record(snapshot);
          else this.recordFailure(null);
        }
        if (!received) this.update((data) => ({ ...data, fetching: false }));
        return received;
      }
      const snapshot = await this.read();
      if (!isCurrent()) return false;
      return this.record(snapshot);
    } catch (error) {
      if (!isCurrent()) return false;
      this.recordFailure(error);
      return true;
    }
  }

  private record(snapshot: SystemSnapshot) {
    const { cpu, memory, swap, loadAverage, storage, diskIo, network, thermals, sampledAt, gpu } = snapshot;
    const current = this.client.getQueryData<MonitorData>(systemMonitorKey);
    const recordGpuSample = gpu && this.gpuArmed && this.gpuSelectedAt !== null
      && Date.parse(gpu.sampledAt) >= this.gpuSelectedAt && gpu.sampledAt !== current?.gpu.snapshot?.sampledAt;
    const isNew = current?.snapshot?.sampledAt !== sampledAt;
    this.update((data) => ({
      ...data,
      fetching: false,
      awaitingFresh: !isNew && data.awaitingFresh,
      snapshot,
      failure: null,
      cpu: cpu.status === 'ready' ? { reading: cpu, sampledAt } : data.cpu,
      memory: memory.status === 'ready' ? { reading: memory, sampledAt } : data.memory,
      swap: swap && (swap.status === 'ready' || swap.status === 'notConfigured')
        ? { reading: swap, sampledAt }
        : data.swap,
      loadAverage: loadAverage?.status === 'ready' ? { reading: loadAverage, sampledAt } : data.loadAverage,
      storage: storage?.status === 'ready' ? { reading: storage, sampledAt } : data.storage,
      diskIo: diskIo?.status === 'ready' ? { reading: diskIo, sampledAt } : data.diskIo,
      network: network?.status === 'ready' && network.interfaceCount > 0
        ? { reading: network, sampledAt }
        : data.network,
      networkInterfaces: network?.interfaces
        ? { reading: network.interfaces, sampledAt }
        : data.networkInterfaces,
      gpu: recordGpuSample ? recordGpu(data.gpu, gpu, this.gpuGap || this.gapBefore, HISTORY_LIMIT) : data.gpu,
      thermals: thermals?.status === 'ready' ? { reading: thermals, sampledAt } : data.thermals,
      history: isNew ? appendPoint(data.history, {
        sampledAt,
        cpuPercent: cpu.usagePercent,
        memoryPercent: memory.status === 'ready' ? 100 * memory.usedBytes / memory.totalBytes : null,
        gapBefore: this.gapBefore,
        network: network ? networkHistory(network) : undefined,
      }) : data.history,
    }));
    if (gpu && recordGpuSample) this.gpuGap = false;
    if (isNew) this.gapBefore = false;
    return isNew;
  }

  private recordFailure(error: unknown) {
    this.gapBefore = true;
    this.gpuGap = true;
    this.update((data) => ({
      ...data,
      fetching: false,
      failure: normalizeIpcError(error, 'DevOS could not complete the system sample.'),
      history: appendPoint(data.history, {
        sampledAt: null, cpuPercent: null, memoryPercent: null, gapBefore: true,
      }),
    }));
  }

  private update(update: (data: MonitorData) => MonitorData) {
    this.client.setQueryData<MonitorData>(systemMonitorKey, (data) => ({
      ...update(data ?? emptyMonitor),
      now: this.time.now(),
    }));
  }
}

function networkHistory(network: NetworkMetric): NetworkHistory {
  const interfaces: Record<string, NetworkRates> = Object.create(null);
  const members: string[] = [];
  for (const row of network.interfaces ?? []) {
    if (row.includedInTotal) members.push(row.id);
    if (row.rxBytesPerSec !== null && row.txBytesPerSec !== null) {
      interfaces[row.id] = [row.rxBytesPerSec, row.txBytesPerSec];
    }
  }
  return {
    total: network.status === 'ready' && network.interfaceCount > 0 ? [network.rxBytesPerSec, network.txBytesPerSec] : null,
    members: members.join(','),
    interfaces,
  };
}

function appendPoint(history: HistoryPoint[], point: HistoryPoint): HistoryPoint[] {
  return [...history.slice(-(HISTORY_LIMIT - 1)), point];
}
