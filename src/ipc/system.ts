import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError, type IpcError } from './settings';

export type SystemIssueCode =
  | 'SOURCE_MISSING' | 'PERMISSION_DENIED' | 'READ_FAILED' | 'MALFORMED_DATA'
  | 'COUNTERS_RESET' | 'NO_CPU_DELTA' | 'LIMIT_REACHED';

type DataIssue = { source: 'cpu' | 'memory'; code: SystemIssueCode; affectedCount: number };
type Cpu = { status: 'ready'; usagePercent: number; intervalMs: number; issue: null }
  | { status: 'initializing'; usagePercent: null; intervalMs: null; issue: null }
  | { status: 'unavailable'; usagePercent: null; intervalMs: null; issue: DataIssue };
type Memory = {
  status: 'ready'; totalBytes: number; availableBytes: number; usedBytes: number; issue: null;
} | {
  status: 'unavailable'; totalBytes: null; availableBytes: null; usedBytes: null; issue: DataIssue;
};

export type SystemSnapshot = { sampledAt: string; cpu: Cpu; memory: Memory };

export async function getSystemSnapshot(): Promise<SystemSnapshot> {
  if (document.visibilityState !== 'visible') {
    throw { code: 'UNAVAILABLE', message: 'System monitoring paused.', retryable: true } satisfies IpcError;
  }
  try {
    return await invoke<SystemSnapshot>('get_system_snapshot', {});
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the system sample.');
  }
}
