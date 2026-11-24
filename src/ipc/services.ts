import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError } from './settings';

export type ManifestSource = 'package.json';
export type RunnerSource = 'lockfile' | 'default';

export type ManifestReadStatus =
  | 'available'
  | 'missing'
  | 'malformed'
  | 'tooLarge'
  | 'symlinkRejected'
  | 'notRegularFile'
  | 'permissionDenied'
  | 'unreadable';

export type ApprovalStatus =
  | 'approved'
  | 'scriptChanged'
  | 'scriptRemoved'
  | 'scriptUnreadable'
  | 'projectUnavailable'
  | 'cwdUnavailable'
  | 'executableUnavailable'
  | 'needsReview';

export type ScriptDrift = {
  approvedScript: string;
  currentScript: string;
  previewIdentical: boolean;
};

export type EnvPreview = {
  passedNames: string[];
  filteredCount: number;
};

export type ServiceDefinition = {
  id: string;
  projectId: string;
  projectName: string;
  name: string;
  executable: string;
  resolvedExecutable: string | null;
  args: string[];
  relativeCwd: string;
  verifiedCwd: string;
  healthUrl: string | null;
  manifestSource: ManifestSource | null;
  manifestScriptName: string | null;
  approvedScriptPreview: string | null;
  approvalStatus: ApprovalStatus;
  approvedAt: string;
  createdAt: string;
  updatedAt: string;
  scriptDrift: ScriptDrift | null;
  envPreview: EnvPreview;
};

export type ScriptSuggestion = {
  scriptName: string;
  scriptDisplayName: string;
  scriptDisplay: string;
  scriptSha256: string;
  suggestedExecutable: string;
  suggestedArgs: string[];
};

export type ProjectScripts = {
  projectId: string;
  status: ManifestReadStatus;
  runner: string;
  runnerSource: RunnerSource;
  truncated: boolean;
  suggestions: ScriptSuggestion[];
};

export type CreateServiceInput = {
  projectId: string;
  name: string;
  executable: string;
  args: string[];
  relativeCwd: string;
  healthUrl: string | null;
  manifestSource: ManifestSource | null;
  manifestScriptName: string | null;
  convertedFromScript: string | null;
};

export type UpdateServiceInput = {
  serviceId: string;
  name: string;
  executable: string;
  args: string[];
  relativeCwd: string;
  healthUrl: string | null;
  manifestSource: ManifestSource | null;
  manifestScriptName: string | null;
};

export type ServiceMutationResult =
  | { outcome: 'saved'; definition: ServiceDefinition; approvalGranted: boolean }
  | { outcome: 'cancelled' }
  | { outcome: 'changedDuringReview' };

export type ServiceDeleteResult = { outcome: 'deleted' | 'cancelled' };

export type ServiceRunState =
  | 'starting'
  | 'running'
  | 'stopping'
  | 'exited'
  | 'failed'
  | 'unknown';

export type ServiceHealthStatus = 'checking' | 'healthy' | 'unhealthy';

export type HealthFailureReason =
  | 'connectionRefused'
  | 'timedOut'
  | 'httpStatus'
  | 'redirectBlocked'
  | 'invalidHttpResponse'
  | 'tlsUntrusted'
  | 'tlsUnavailable'
  | 'tlsError'
  | 'connectionFailed';

export type ServiceRunHealth = {
  status: ServiceHealthStatus;
  checkedAt: string | null;
  lastHealthyAt: string | null;
  httpStatus: number | null;
  latencyMs: number | null;
  consecutiveFailures: number;
  failureReason: HealthFailureReason | null;
};

export type ServiceRun = {
  runId: string;
  serviceId: string;
  state: ServiceRunState;
  startedAt: string;
  endedAt: string | null;
  exitCode: number | null;
  signal: string | number | null;
  outcomeReason: string | null;
  forceStopAvailable: boolean;
  stopRetryAvailable?: boolean;
  escapedDescendantsWarning: boolean;
  health?: ServiceRunHealth | null;
};

export type ServiceRunList = {
  runs: ServiceRun[];
  supervisorAvailable: boolean;
  supervisorIssue: string | null;
};

export type ForceStopResult =
  | { outcome: 'forced'; run: ServiceRun }
  | { outcome: 'signalSent'; run: ServiceRun }
  | { outcome: 'alreadyExited'; run: ServiceRun }
  | { outcome: 'cancelled' };

export type LogStream = 'stdout' | 'stderr';
export type LogBufferStatus = 'available' | 'unavailable';
export type LogUnavailableReason =
  | 'evicted'
  | 'previousSession'
  | 'leftRunning'
  | 'supervisorUnavailable';

export type ServiceLogEntry = {
  sequence: number;
  timestamp: string;
  stream: LogStream;
  text: string;
  truncated: boolean;
  redacted: boolean;
};

export type GetServiceRunLogsInput = {
  runId: string;
  afterSequence?: number | null;
  beforeSequence?: number | null;
  limit?: number | null;
};

export type ServiceRunLogs = {
  serviceId: string;
  runId: string;
  status: LogBufferStatus;
  unavailableReason: LogUnavailableReason | null;
  entries: ServiceLogEntry[];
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

type Commands = {
  list_service_definitions: { args: Record<string, never>; result: { services: ServiceDefinition[] } };
  suggest_project_scripts: { args: { projectId: string }; result: ProjectScripts };
  create_service_definition: { args: CreateServiceInput; result: ServiceMutationResult };
  update_service_definition: { args: UpdateServiceInput; result: ServiceMutationResult };
  approve_service_definition: { args: { serviceId: string }; result: ServiceMutationResult };
  delete_service_definition: { args: { serviceId: string }; result: ServiceDeleteResult };
  start_service: { args: { serviceId: string }; result: ServiceRun };
  stop_service: { args: { runId: string }; result: ServiceRun };
  force_stop_service: { args: { runId: string }; result: ForceStopResult };
  list_service_runs: { args: Record<string, never>; result: ServiceRunList };
  get_service_run_logs: { args: GetServiceRunLogsInput; result: ServiceRunLogs };
};

async function invokeServices<T extends keyof Commands>(
  command: T,
  args: Commands[T]['args'],
): Promise<Commands[T]['result']> {
  try {
    return await invoke<Commands[T]['result']>(command, args);
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the service definition request.');
  }
}

export function listServiceDefinitions() {
  return invokeServices('list_service_definitions', {});
}

export function suggestProjectScripts(projectId: string) {
  return invokeServices('suggest_project_scripts', { projectId });
}

export function createServiceDefinition(input: CreateServiceInput) {
  return invokeServices('create_service_definition', input);
}

export function updateServiceDefinition(input: UpdateServiceInput) {
  return invokeServices('update_service_definition', input);
}

export function approveServiceDefinition(serviceId: string) {
  return invokeServices('approve_service_definition', { serviceId });
}

export function deleteServiceDefinition(serviceId: string) {
  return invokeServices('delete_service_definition', { serviceId });
}

export function startService(serviceId: string) {
  return invokeServices('start_service', { serviceId });
}

export function stopService(runId: string) {
  return invokeServices('stop_service', { runId });
}

export function forceStopService(runId: string) {
  return invokeServices('force_stop_service', { runId });
}

export function listServiceRuns() {
  return invokeServices('list_service_runs', {});
}

export function getServiceRunLogs(input: GetServiceRunLogsInput) {
  return invokeServices('get_service_run_logs', input);
}
