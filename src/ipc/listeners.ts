import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError } from './settings';

export type ListenerIssueCode =
  | 'SOURCE_MISSING' | 'PERMISSION_DENIED' | 'READ_FAILED' | 'MALFORMED_DATA'
  | 'LIMIT_REACHED' | 'TIMEOUT' | 'PAUSED' | 'SOCKET_IDENTITY_UNAVAILABLE'
  | 'PROCESS_NOT_VISIBLE' | 'PROCESS_EXITED' | 'MULTIPLE_PROCESSES'
  | 'OUTSIDE_REGISTERED_PROJECTS' | 'REGISTRY_UNAVAILABLE' | 'PROJECT_ROOT_UNAVAILABLE' | 'CWD_UNAVAILABLE';

type TableSource = 'tcp4' | 'tcp6' | 'udp4' | 'udp6';
type Issue = { source: TableSource | 'processes'; code: ListenerIssueCode; affectedCount: number };
type TableCoverage = {
  source: TableSource;
  status: 'complete' | 'partial' | 'unavailable';
  observedCount: number | null;
};

export type ListenerRow = {
  id: string;
  inode: string | null;
  protocol: 'tcp' | 'udp';
  addressFamily: 'ipv4' | 'ipv6';
  localAddress: string;
  localPort: number;
  isWildcard: boolean;
  ownerUid: number | null;
  ownerScope: 'mine' | 'other' | 'unknown';
  ownerIssue: ListenerIssueCode | null;
  socketIdentityIssue: ListenerIssueCode | null;
};

export type ListenerCounts = { sampledAt: string; tables: TableCoverage[]; issues: Issue[] };
export type ListenerSnapshot = ListenerCounts & { listeners: ListenerRow[] };

export type ProcessAttribution = {
  id: string;
  pid: number | null;
  processName: string | null;
  issue: ListenerIssueCode | null;
  projectId: string | null;
  projectMatchReason: ListenerIssueCode | null;
};

export type ProcessSnapshot = {
  sampledAt: string;
  processes: ProcessAttribution[];
  issues: Issue[];
};

async function read<T>(command: 'list_listeners' | 'get_listener_counts' | 'get_listener_processes') {
  try {
    return await invoke<T>(command, {});
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the listening ports read.');
  }
}

export function listListeners() {
  return read<ListenerSnapshot>('list_listeners');
}

export function getListenerCounts() {
  return read<ListenerCounts>('get_listener_counts');
}

export function getListenerProcesses() {
  return read<ProcessSnapshot>('get_listener_processes');
}
