import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError, type IpcError } from './settings';

export type SystemIssueCode =
  | 'SOURCE_MISSING'
  | 'PERMISSION_DENIED'
  | 'READ_FAILED'
  | 'MALFORMED_DATA'
  | 'COUNTERS_RESET'
  | 'NO_CPU_DELTA'
  | 'NO_TIME_DELTA'
  | 'LIMIT_REACHED'
  | 'UNSUPPORTED_FS';

export type SystemSource =
  | 'cpu'
  | 'memory'
  | 'swap'
  | 'loadAverage'
  | 'storage'
  | 'diskIo'
  | 'network'
  | 'thermals'
  | 'processes';

export type SystemDataIssue = {
  source: SystemSource;
  code: SystemIssueCode;
  affectedCount: number;
};

export type Cpu =
  | { status: 'ready'; usagePercent: number; intervalMs: number; issue: null }
  | { status: 'initializing'; usagePercent: null; intervalMs: null; issue: null }
  | { status: 'unavailable'; usagePercent: null; intervalMs: null; issue: SystemDataIssue };

export type Memory =
  | { status: 'ready'; totalBytes: number; availableBytes: number; usedBytes: number; issue: null }
  | { status: 'unavailable'; totalBytes: null; availableBytes: null; usedBytes: null; issue: SystemDataIssue };

export type SwapMetric =
  | { status: 'ready'; totalBytes: number; availableBytes: number; usedBytes: number; issue: null }
  | { status: 'notConfigured'; totalBytes: 0; availableBytes: 0; usedBytes: 0; issue: null }
  | { status: 'unavailable'; totalBytes: null; availableBytes: null; usedBytes: null; issue: SystemDataIssue };

export type LoadAverageMetric =
  | { status: 'ready'; one: number; five: number; fifteen: number; logicalCores: number; issue: null }
  | { status: 'unavailable'; one: null; five: null; fifteen: null; logicalCores: null; issue: SystemDataIssue };

export type StorageMount = {
  id: 'root' | 'home';
  label: string;
  mountPoint: string;
  filesystem: string;
  sharedHome: boolean;
  totalBytes: number;
  usedBytes: number;
  availableBytes: number;
};

export type StorageMetric =
  | { status: 'ready'; mounts: StorageMount[]; issue: SystemDataIssue | null }
  | { status: 'unavailable'; mounts: StorageMount[]; issue: SystemDataIssue };

export type DiskIoMetric =
  | { status: 'ready'; readBytesPerSec: number; writeBytesPerSec: number; intervalMs: number; deviceCount: number; issue: null }
  | { status: 'initializing'; readBytesPerSec: null; writeBytesPerSec: null; intervalMs: null; deviceCount: number; issue: null }
  | { status: 'unavailable'; readBytesPerSec: null; writeBytesPerSec: null; intervalMs: null; deviceCount: null; issue: SystemDataIssue };

export type NetworkInterface = {
  id: string;
  name: string;
  linkState: 'up' | 'down' | 'lowerLayerDown' | 'dormant' | 'testing' | 'notPresent' | 'unknown';
  includedInTotal: boolean;
  status: 'ready' | 'initializing' | 'unavailable';
  rxBytesPerSec: number | null;
  txBytesPerSec: number | null;
  totalRxBytes: number | null;
  totalTxBytes: number | null;
  issue: SystemIssueCode | null;
};

export type NetworkMetric = (
  | { status: 'ready'; rxBytesPerSec: number; txBytesPerSec: number; totalRxBytes: number; totalTxBytes: number; intervalMs: number; interfaceCount: number; issue: null }
  | { status: 'initializing'; rxBytesPerSec: null; txBytesPerSec: null; totalRxBytes: number; totalTxBytes: number; intervalMs: null; interfaceCount: number; issue: null }
  | { status: 'unavailable'; rxBytesPerSec: null; txBytesPerSec: null; totalRxBytes: null; totalTxBytes: null; intervalMs: null; interfaceCount: null; issue: SystemDataIssue }
) & { interfaces: NetworkInterface[] | null };

export type ThermalSensor = {
  id: string;
  label: string;
  celsius: number;
  criticalCelsius: number | null;
};

export type ThermalsMetric =
  | { status: 'ready'; sensors: ThermalSensor[]; issue: null }
  | { status: 'unavailable'; sensors: ThermalSensor[]; issue: SystemDataIssue };

export type GpuIssue =
  | 'unsupported' | 'sampling' | 'missingTool' | 'driverUnavailable' | 'sleeping' | 'permissionDenied'
  | 'readFailed' | 'malformedData' | 'limitReached' | 'timeout';
export type GpuReading = { value: number; issue: null } | { value: null; issue: GpuIssue };
export type GpuEngine = { id: string; label: string; utilizationPercent: GpuReading };
export type GpuDevice = {
  id: string;
  name: string;
  vendor: 'amd' | 'intel' | 'nvidia' | 'other';
  driver: string | null;
  utilizationPercent: GpuReading;
  memoryUsedBytes: GpuReading;
  memoryTotalBytes: GpuReading;
  temperatureCelsius: GpuReading;
  powerWatts: GpuReading;
  clockMhz?: GpuReading;
  memoryKind?: 'shared' | 'dedicated';
  engines?: GpuEngine[];
  intelCounterAccess?: 'helperMissing' | 'accountNotAuthorized' | 'helperUnavailable';
};
export type GpuSnapshot = { sampledAt: string; devices: GpuDevice[]; issue: GpuIssue | null; truncated: boolean };

export type ProcessCpuStatus = 'ready' | 'initializing' | 'unavailable';

export type SystemProcess = {
  id: string;
  pid: number;
  name: string;
  cpuStatus: ProcessCpuStatus;
  cpuPercent: number | null;
  cpuIssue: SystemIssueCode | null;
  memoryBytes: number;
};

export type ProcessSignalAction = 'terminate' | 'kill';

export type ProcessSignalOutcome = 'sent' | 'cancelled' | 'alreadyExited';

export type ProcessSignalResult = {
  outcome: ProcessSignalOutcome;
  message?: string;
};

export type ProcessesSnapshot = {
  sampledAt: string;
  status: 'ready' | 'unavailable';
  processes: SystemProcess[] | null;
  truncated: boolean;
  issue: SystemDataIssue | null;
};

export type SystemSnapshot = {
  sampledAt: string;
  cpu: Cpu;
  memory: Memory;
  swap: SwapMetric;
  loadAverage: LoadAverageMetric;
  storage: StorageMetric;
  diskIo: DiskIoMetric;
  network: NetworkMetric;
  thermals: ThermalsMetric;
  gpu?: GpuSnapshot;
  processes?: ProcessesSnapshot;
};

type SystemCommands = {
  get_system_snapshot: { args: Record<string, never>; result: SystemSnapshot };
  signal_system_process: {
    args: { processId: string; action: ProcessSignalAction };
    result: ProcessSignalResult;
  };
};

async function invokeSystem<T extends keyof SystemCommands>(
  command: T,
  args: SystemCommands[T]['args'],
  fallback: string,
): Promise<SystemCommands[T]['result']> {
  try {
    return await invoke<SystemCommands[T]['result']>(command, args);
  } catch (error) {
    throw normalizeIpcError(error, fallback);
  }
}

export async function getSystemSnapshot(): Promise<SystemSnapshot> {
  if (document.visibilityState !== 'visible') {
    throw { code: 'UNAVAILABLE', message: 'System monitoring paused.', retryable: true } satisfies IpcError;
  }
  return invokeSystem('get_system_snapshot', {}, 'DevOS could not complete the system sample.');
}

export type MonitorSample = { sequence: number; snapshot: SystemSnapshot | null };

export async function setSystemMonitoring(active: boolean): Promise<void> {
  await invoke('set_system_monitoring', { active });
}

export async function setSystemGpuSelection(gpuSelected: boolean): Promise<void> {
  await invoke('set_system_monitoring', { gpuSelected });
}

export async function setSystemProcessesSelection(processesSelected: boolean): Promise<void> {
  await invoke('set_system_monitoring', { processesSelected });
}

export async function readSystemMonitor(refresh: boolean, afterSequence: number | null): Promise<MonitorSample[]> {
  if (document.visibilityState !== 'visible') {
    throw { code: 'UNAVAILABLE', message: 'System monitoring display paused.', retryable: true } satisfies IpcError;
  }
  return invoke<MonitorSample[]>('read_system_monitor', { refresh, afterSequence });
}

export function signalSystemProcess(
  processId: string,
  action: ProcessSignalAction,
): Promise<ProcessSignalResult> {
  return invokeSystem(
    'signal_system_process',
    { processId, action },
    'DevOS could not signal the selected process.',
  );
}
