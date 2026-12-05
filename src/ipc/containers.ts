import { invoke } from '@tauri-apps/api/core';
import type { LogEntry, LogStream } from '../components/ui/log-viewer';
import { normalizeIpcError, type IpcError } from './settings';

export type AdapterStatus =
  | 'disabled'
  | 'available'
  | 'socketMissing'
  | 'permissionDenied'
  | 'daemonUnavailable'
  | 'unsupportedApi';

export type SocketScope = 'system' | 'rootless' | 'namedPipe';

export type ContainerState =
  | 'running'
  | 'paused'
  | 'restarting'
  | 'exited'
  | 'created'
  | 'dead'
  | 'removing'
  | 'unknown';

export type ContainerHealthStatus = 'healthy' | 'unhealthy' | 'starting' | 'none';

export type PortProtocol = 'tcp' | 'udp' | 'sctp' | 'other';
export type PortBindScope = 'loopback' | 'wildcard' | 'specific' | 'internal';

export type ContainerPortBinding = {
  containerPort: number;
  protocol: PortProtocol;
  hostIp: string | null;
  hostPort: number | null;
  scope: PortBindScope;
};

export type ComposeMetadata = {
  project: string;
  service: string | null;
  containerNumber: number | null;
  oneOff: boolean;
  projectId: string | null;
};

export type ContainerSummary = {
  id: string;
  shortId: string;
  name: string;
  image: string;
  commandPreview: string;
  state: ContainerState;
  statusText: string;
  health: ContainerHealthStatus;
  createdAt: string | null;
  ports: ContainerPortBinding[];
  compose: ComposeMetadata | null;
};

export type ImageSummary = {
  id: string;
  shortId: string;
  repository: string;
  tag: string;
  sizeBytes: number;
  containersCount: number | null;
  createdAt: string | null;
};

export type NetworkSummary = {
  id: string;
  shortId: string;
  name: string;
  driver: string;
  scope: string;
  internal: boolean;
  attachable: boolean;
  composeProject: string | null;
};

export type VolumeSummary = {
  name: string;
  driver: string;
  scope: string;
  createdAt: string | null;
  composeProject: string | null;
};

export type ContainerIssueSource = 'engine' | 'containers' | 'images' | 'networks' | 'volumes';
export type ContainerIssueCode = 'LIMIT_REACHED' | 'READ_FAILED' | 'MALFORMED_DATA' | 'TIMEOUT';

export type ContainerIssue = {
  source: ContainerIssueSource;
  code: ContainerIssueCode;
  message: string;
};

export type ContainerInventorySnapshot = {
  sampledAt: string;
  adapterStatus: AdapterStatus;
  socketScope: SocketScope | null;
  engineVersion: string | null;
  apiVersion: string | null;
  containers: ContainerSummary[];
  images: ImageSummary[];
  networks: NetworkSummary[];
  volumes: VolumeSummary[];
  issues: ContainerIssue[];
};

export type ContainerNetworkAttachment = {
  networkName: string;
  ipv4Address: string | null;
  ipv6Address: string | null;
};

export type ContainerMountSummary = {
  kind: 'bind' | 'volume' | 'tmpfs' | 'other';
  volumeName: string | null;
  destination: string;
  readOnly: boolean;
};

export type ContainerEnvPreview = {
  visibleNames: string[];
  redactedCount: number;
};

export type ContainerDetail = {
  sampledAt: string;
  id: string;
  shortId: string;
  name: string;
  image: string;
  imageId: string;
  state: ContainerState;
  statusText: string;
  health: ContainerHealthStatus;
  exitCode: number | null;
  errorMessage: string | null;
  createdAt: string | null;
  startedAt: string | null;
  finishedAt: string | null;
  command: string[];
  workingDir: string | null;
  restartPolicy: string | null;
  restartMaxRetries: number | null;
  networkMode: string | null;
  ports: ContainerPortBinding[];
  networks: ContainerNetworkAttachment[];
  mounts: ContainerMountSummary[];
  envPreview: ContainerEnvPreview;
  compose: ComposeMetadata | null;
};

export type ContainerAction = 'start' | 'stop' | 'restart';

export type ContainerActionResult =
  | { outcome: 'completed'; detail: ContainerDetail }
  | { outcome: 'alreadyInState'; detail: ContainerDetail }
  | { outcome: 'cancelled' };

export type ContainerLogUnavailableReason =
  | 'notFound'
  | 'socketUnavailable'
  | 'permissionDenied'
  | 'malformedStream'
  | 'daemonError';

export type ContainerLogBufferStatus = 'available' | 'unavailable';

export type ContainerLogs = {
  containerId: string;
  sessionId: string;
  active: boolean;
  status: ContainerLogBufferStatus;
  unavailableReason: ContainerLogUnavailableReason | null;
  streamError: string | null;
  entries: LogEntry[];
  firstRetainedSequence: number | null;
  lastSequence: number;
  hasMoreBefore: boolean;
  gapBeforeCursor: boolean;
  retainedBytes: number;
  maxBytes: number;
  droppedLines: number;
  droppedBytes: number;
  truncatedLines: number;
  redactedCount: number;
};

export type { LogEntry as ContainerLogEntry, LogStream as ContainerLogStream };

export type GetContainerLogsInput = {
  containerId: string;
  sessionId?: string;
  afterSequence?: number;
  beforeSequence?: number;
  limit?: number;
};

export async function getContainerLogs(input: GetContainerLogsInput): Promise<ContainerLogs> {
  try {
    return await invoke<ContainerLogs>('get_container_logs', input);
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not load container logs.');
  }
}

export async function listContainers(): Promise<ContainerInventorySnapshot> {
  if (typeof document !== 'undefined' && document.visibilityState !== 'visible') {
    throw { code: 'UNAVAILABLE', message: 'Container monitoring paused.', retryable: true } satisfies IpcError;
  }
  try {
    return await invoke<ContainerInventorySnapshot>('list_containers', {});
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the container request.');
  }
}

export async function getContainerDetails(containerId: string): Promise<ContainerDetail> {
  try {
    return await invoke<ContainerDetail>('get_container_details', { containerId });
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the container request.');
  }
}

export async function containerAction(
  containerId: string,
  action: ContainerAction,
): Promise<ContainerActionResult> {
  try {
    return await invoke<ContainerActionResult>('container_action', { containerId, action });
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the container action.');
  }
}
