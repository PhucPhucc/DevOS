import { mutationOptions, queryOptions, type QueryClient } from '@tanstack/react-query';
import { AttentionPoll, type PollClock, pollClock } from '../../app/attention-poll';
import type { WindowAttention } from '../../app/window-attention';
import {
  listServiceDefinitions,
  listServiceRuns,
  startService,
  suggestProjectScripts,
  type ApprovalStatus,
  type ForceStopResult,
  type ManifestReadStatus,
  type ProjectScripts,
  type ServiceDefinition,
  type ServiceMutationResult,
  type ServiceRun,
  type ServiceRunList,
  type ServiceRunState,
} from '../../ipc/services';
import { normalizeIpcError, type IpcError } from '../../ipc/settings';

export const serviceRunsKey = ['services', 'runs'] as const;
export const serviceRunsStatusKey = ['services', 'runs', 'status'] as const;

export type ServiceRunsStatus = {
  active: boolean;
  fetching: boolean;
  failure: IpcError | null;
};

export const emptyServiceRunsStatus: ServiceRunsStatus = {
  active: false,
  fetching: false,
  failure: null,
};

export const serviceDefinitionsQuery = queryOptions<{ services: ServiceDefinition[] }, IpcError>({
  queryKey: ['services', 'definitions'],
  queryFn: listServiceDefinitions,
  networkMode: 'always',
  retry: (attempt, error) => attempt < 2 && error.retryable,
});

export const serviceRunsQuery = queryOptions<ServiceRunList, IpcError>({
  queryKey: serviceRunsKey,
  queryFn: listServiceRuns,
  networkMode: 'always',
  retry: (attempt, error) => attempt < 2 && error.retryable,
});

export class ServiceRunsMonitor {
  private readonly poll: AttentionPoll;

  constructor(
    private readonly client: QueryClient,
    private readonly read: () => Promise<ServiceRunList> = listServiceRuns,
    time: PollClock = pollClock,
  ) {
    this.poll = new AttentionPoll(
      {
        interval: 2_000,
        sample: (isCurrent) => this.sample(isCurrent),
        onAttention: (active) =>
          this.updateStatus((status) => ({
            ...status,
            active,
            fetching: false,
          })),
        onStart: () =>
          this.updateStatus((status) => ({ ...status, fetching: true })),
      },
      time,
    );
  }

  setAttention = (mode: WindowAttention) => {
    if (mode !== 'hidden') {
      this.poll.setInterval(mode === 'focused' ? 2_000 : 5_000);
    }
    this.poll.setActive(mode !== 'hidden');
  };

  refresh = () => this.poll.refresh();

  private async sample(isCurrent: () => boolean) {
    try {
      const result = await this.read();
      if (!isCurrent()) return false;
      this.client.setQueryData<ServiceRunList>(serviceRunsKey, result);
      this.updateStatus((status) => ({
        ...status,
        fetching: false,
        failure: null,
      }));
      return true;
    } catch (error) {
      if (!isCurrent()) return false;
      this.updateStatus((status) => ({
        ...status,
        fetching: false,
        failure: normalizeIpcError(error, 'DevOS could not refresh service runs.'),
      }));
      return true;
    }
  }

  private updateStatus(reduce: (state: ServiceRunsStatus) => ServiceRunsStatus) {
    this.client.setQueryData<ServiceRunsStatus>(
      serviceRunsStatusKey,
      (state) => reduce(state ?? emptyServiceRunsStatus),
    );
  }
}

export function projectScriptsQuery(projectId: string) {
  return queryOptions<ProjectScripts, IpcError>({
    queryKey: ['services', 'scripts', projectId],
    queryFn: () => suggestProjectScripts(projectId),
    networkMode: 'always',
    retry: false,
  });
}

export const approvalStatusMeta: Record<
  ApprovalStatus,
  { label: string; tone: 'success' | 'warning' | 'danger' | 'neutral'; detail: string }
> = {
  approved: {
    label: 'Approved',
    tone: 'success',
    detail: 'Definition matches the native approval record.',
  },
  scriptChanged: {
    label: 'Script changed',
    tone: 'warning',
    detail: 'The package.json script text changed since it was approved.',
  },
  scriptRemoved: {
    label: 'Script removed',
    tone: 'danger',
    detail: 'The tracked script is no longer present in package.json.',
  },
  scriptUnreadable: {
    label: 'Script unreadable',
    tone: 'danger',
    detail: 'package.json could not be safely read or parsed.',
  },
  projectUnavailable: {
    label: 'Project unavailable',
    tone: 'danger',
    detail: 'The registered project folder is missing, changed, inaccessible, or could not be verified.',
  },
  cwdUnavailable: {
    label: 'Folder unavailable',
    tone: 'danger',
    detail: 'The configured working folder could not be verified beneath the project root.',
  },
  executableUnavailable: {
    label: 'Executable unavailable',
    tone: 'danger',
    detail: 'The approved executable could not be found or is no longer executable.',
  },
  needsReview: {
    label: 'Needs review',
    tone: 'warning',
    detail: 'Execution details or project verification identity changed since the last approval. Review and approve once to re-confirm this service.',
  },
};

export const manifestStatusText: Record<ManifestReadStatus, string> = {
  available: 'Scripts loaded from package.json.',
  missing: 'No package.json file in this project root. Enter a command manually.',
  malformed: 'package.json could not be parsed as valid JSON scripts.',
  tooLarge: 'package.json exceeds the 256 KiB read limit.',
  symlinkRejected: 'package.json is a symbolic link and was ignored for safety.',
  notRegularFile: 'package.json is not a regular file and was ignored for safety.',
  permissionDenied: 'Permission denied while reading package.json.',
  unreadable: 'package.json could not be read.',
};

const packageRunners = new Set(['bun', 'pnpm', 'yarn', 'npm']);

export function matchesTrackedScriptCommand(
  executable: string,
  args: readonly string[],
  scriptName: string,
): boolean {
  const trimmedExec = executable.trim();
  const slashIndex = trimmedExec.lastIndexOf('/');
  const basename = slashIndex >= 0 ? trimmedExec.slice(slashIndex + 1) : trimmedExec;
  return packageRunners.has(basename) && args.length === 2 && args[0] === 'run' && args[1] === scriptName;
}

export function isNameOnlyServiceEdit(
  existing: ServiceDefinition,
  draft: {
    name: string;
    executable: string;
    args: readonly string[];
    relativeCwd: string;
    healthUrl: string;
    trackedScriptName: string | null;
  },
): boolean {
  const normalizedCwd = draft.relativeCwd.trim() === '.' ? '' : draft.relativeCwd.trim();
  const normalizedHealth = draft.healthUrl.trim() || null;
  const manifestMatches =
    (draft.trackedScriptName === null && existing.manifestSource === null) ||
    (draft.trackedScriptName !== null &&
      existing.manifestSource === 'package.json' &&
      existing.manifestScriptName === draft.trackedScriptName);
  return (
    manifestMatches &&
    draft.executable.trim() === existing.executable &&
    draft.args.length === existing.args.length &&
    draft.args.every((arg, index) => arg === existing.args[index]) &&
    normalizedCwd === existing.relativeCwd &&
    normalizedHealth === existing.healthUrl
  );
}

export function formatCommandPreview(executable: string, args: readonly string[]): string {
  return [executable, ...args].join(' ');
}

export function formatServiceMutationFeedback(result: ServiceMutationResult): {
  feedback?: string;
  error?: string;
} {
  if (result.outcome === 'cancelled') {
    return { feedback: 'Approval cancelled. Storage was left unchanged.' };
  }
  if (result.outcome === 'changedDuringReview') {
    return {
      error:
        'Service settings or project files changed while the approval dialog was open. Review and try again.',
    };
  }
  return result.approvalGranted
    ? { feedback: 'Service definition approved and saved.' }
    : { feedback: 'Service name saved. Existing approval status was preserved.' };
}

export function hasTrackedSubdirectoryMismatch(
  trackedScriptName: string | null,
  relativeCwd: string,
): boolean {
  const normalized = relativeCwd.trim();
  return trackedScriptName !== null && normalized !== '' && normalized !== '.';
}

export const runStateMeta: Record<
  ServiceRunState,
  { label: string; tone: 'success' | 'warning' | 'danger' | 'neutral' }
> = {
  starting: { label: 'Starting…', tone: 'warning' },
  running: { label: 'Running', tone: 'success' },
  stopping: { label: 'Stopping…', tone: 'warning' },
  exited: { label: 'Exited', tone: 'neutral' },
  failed: { label: 'Failed', tone: 'danger' },
  unknown: { label: 'Unknown', tone: 'warning' },
};

export function isActiveRunState(state: ServiceRunState): boolean {
  return state === 'starting' || state === 'running' || state === 'stopping';
}

export function formatRunStateBadge(run?: ServiceRun): {
  label: string;
  tone: 'success' | 'warning' | 'danger' | 'neutral';
} {
  if (!run) return { label: 'Stopped', tone: 'neutral' };
  if (run.state === 'exited') {
    if (run.outcomeReason === 'stopped' && (run.signal === 'SIGTERM' || run.signal === 15)) {
      return { label: 'Stopped (SIGTERM)', tone: 'neutral' };
    }
    if (run.exitCode !== null) {
      return { label: `Exited (${run.exitCode})`, tone: 'neutral' };
    }
  }
  return runStateMeta[run.state];
}

const outcomeReasonText: Record<string, string> = {
  app_restarted: 'DevOS restarted while this run was active; state could not be verified.',
  left_running_on_exit: 'Left running outside DevOS when DevOS closed.',
  stopped: 'Stopped gracefully after SIGTERM.',
  graceful_stop: 'Stopped gracefully after SIGTERM.',
  force_stopped: 'Force-stopped with SIGKILL.',
  forced_stop: 'Force-stopped with SIGKILL.',
  sigkill_sent_cleanup_pending: 'SIGKILL sent; waiting for process group cleanup.',
  liveness_uncertain: 'Process group liveness could not be verified; retaining supervision.',
  post_exec_db_and_signal_failed:
    'Could not record run state or stop the process group after launch; retaining supervision.',
  stop_signal_failed:
    'The stop signal could not be delivered to the process group; retaining supervision.',
  exited_pending_reconciliation:
    'The process group had already exited before the stop signal could be sent; finalizing exit status.',
  exit_status_unavailable:
    'Process group exited, but the leader exit status could not be verified.',
  unexpected_signal: 'Stopped unexpectedly by signal.',
  signaled: 'Process terminated by signal.',
  non_zero_exit: 'Process exited with a non-zero exit code.',
  exited: 'Process exited.',
  spawn_failed: 'Failed to spawn process.',
};

export function formatOutcomeReason(reason: string | null): string | null {
  if (!reason) return null;
  return outcomeReasonText[reason] ?? reason;
}

export function groupRunsByService(
  runs: readonly ServiceRun[] | undefined,
): Map<string, ServiceRun[]> {
  const grouped = new Map<string, ServiceRun[]>();
  if (!runs) return grouped;
  for (const run of runs) {
    const existing = grouped.get(run.serviceId);
    if (existing) existing.push(run);
    else grouped.set(run.serviceId, [run]);
  }
  for (const entries of grouped.values()) {
    entries.sort((a, b) => {
      const aActive = isActiveRunState(a.state) ? 0 : 1;
      const bActive = isActiveRunState(b.state) ? 0 : 1;
      if (aActive !== bActive) return aActive - bActive;
      return b.startedAt.localeCompare(a.startedAt) || b.runId.localeCompare(a.runId);
    });
  }
  return grouped;
}

export function upsertServiceRun(client: QueryClient, run: ServiceRun) {
  client.setQueryData<ServiceRunList>(serviceRunsKey, (previous) => {
    const runs = previous?.runs ?? [];
    const remaining = runs.filter((entry) => entry.runId !== run.runId);
    return {
      supervisorAvailable: previous?.supervisorAvailable ?? true,
      supervisorIssue: previous?.supervisorIssue ?? null,
      runs: [run, ...remaining],
    };
  });
}

export function refreshServiceRuns(
  client: QueryClient,
  runsMonitor?: Pick<ServiceRunsMonitor, 'refresh'>,
) {
  return Promise.all([
    client.invalidateQueries({ queryKey: serviceRunsKey }),
    runsMonitor?.refresh(),
  ]);
}

export function startServiceMutationOptions(
  client: QueryClient,
  runsMonitor?: Pick<ServiceRunsMonitor, 'refresh'>,
  handlers?: {
    onMutate?: () => void;
    onSuccess?: (run: ServiceRun) => void;
    onError?: (error: IpcError) => void;
  },
) {
  return mutationOptions<ServiceRun, IpcError, string>({
    networkMode: 'always',
    retry: false,
    mutationFn: startService,
    onMutate: () => {
      handlers?.onMutate?.();
    },
    onSuccess: (run) => {
      upsertServiceRun(client, run);
      handlers?.onSuccess?.(run);
    },
    onError: (error) => {
      handlers?.onError?.(error);
      void refreshServiceRuns(client, runsMonitor);
    },
  });
}

export function formatForceStopFeedback(result: ForceStopResult): string {
  switch (result.outcome) {
    case 'cancelled':
      return 'Force stop cancelled. The process group was left untouched.';
    case 'alreadyExited':
      return isActiveRunState(result.run.state)
        ? 'The process group had already exited before SIGKILL could be sent; finalizing exit status.'
        : 'The service had already exited before SIGKILL could be sent.';
    case 'signalSent':
      return 'SIGKILL sent; waiting for process group cleanup.';
    case 'forced':
      if (
        isActiveRunState(result.run.state) ||
        result.run.outcomeReason === 'sigkill_sent_cleanup_pending'
      ) {
        return 'SIGKILL sent; waiting for process group cleanup.';
      }
      if (result.run.state === 'unknown') {
        return 'Process group terminated, but final exit status could not be verified.';
      }
      return 'Service force-stopped.';
  }
}
