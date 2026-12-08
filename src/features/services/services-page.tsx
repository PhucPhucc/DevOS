import { memo, useCallback, useEffect, useId, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { skipToken, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { FileText, Info, OctagonAlert, Play, Plus, ShieldAlert, Square, Trash2 } from 'lucide-react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { observeWindowAttention } from '../../app/window-attention';
import { CapabilityBanner } from '../../components/ui/capability-banner';
import { DataTable, navigateTableRows, visibleTableRowButtons, type DataColumn } from '../../components/ui/data-table';
import { FilterBar } from '../../components/ui/filter-bar';
import { LogViewer, type LogStreamFilter, type LogViewerState } from '../../components/ui/log-viewer';
import { RefreshButton } from '../../components/ui/refresh-button';
import { InspectorPane, SplitPane } from '../../components/ui/split-pane';
import { StatusIndicator } from '../../components/ui/status-indicator';
import { ViewTabs } from '../../components/ui/view-tabs';
import type {
  ListenerIssueCode, ListenerRow, ListenerSnapshot, ProcessAttribution, ProcessSnapshot,
} from '../../ipc/listeners';
import {
  approveServiceDefinition,
  createServiceDefinition,
  deleteServiceDefinition,
  forceStopService,
  stopService,
  updateServiceDefinition,
  type CreateServiceInput,
  type ForceStopResult,
  type LogUnavailableReason,
  type ProjectScripts,
  type ServiceDefinition,
  type ServiceDeleteResult,
  type ServiceMutationResult,
  type ServiceRun,
  type ServiceRunList,
  type ServiceRunLogs,
  type UpdateServiceInput,
} from '../../ipc/services';
import type { IpcError } from '../../ipc/settings';
import type { Project } from '../../ipc/workspace';
import { displayPath, workspaceProjects } from '../workspace/workspace-data';
import type { Feed } from './listener-monitor';
import { useListenerMonitor } from './listener-provider';
import {
  approvalStatusMeta,
  DEFAULT_RENDERED_LOG_LINES,
  describeServiceHealth,
  EARLIER_LOG_FETCH_LIMIT,
  emptyServiceRunLogsStatus,
  emptyServiceRunsStatus,
  formatCommandPreview,
  formatForceStopFeedback,
  formatLogUnavailableMessage,
  formatOutcomeReason,
  formatRunStateBadge,
  formatServiceHealthBadge,
  formatServiceMutationFeedback,
  groupRunsByService,
  hasTrackedSubdirectoryMismatch,
  isActiveRunState,
  isNameOnlyServiceEdit,
  manifestStatusText,
  matchesTrackedScriptCommand,
  MAX_CLIENT_LOG_ENTRIES,
  projectScriptsQuery,
  purgeServiceLogsForService,
  refreshServiceRuns,
  serviceDefinitionsQuery,
  ServiceRunLogsMonitor,
  serviceRunLogsKey,
  serviceRunLogsStatusKey,
  ServiceRunsMonitor,
  serviceRunsQuery,
  serviceRunsStatusKey,
  sliceRenderedLogWindow,
  startServiceMutationOptions,
  upsertServiceDefinition,
  upsertServiceRun,
  type ServiceLogWatchTarget,
  type ServiceRunLogsStatus,
  type ServiceRunsStatus,
} from './services-data';

const issueText: Record<ListenerIssueCode, string> = {
  SOURCE_MISSING: 'Kernel data is missing',
  PERMISSION_DENIED: 'Permission denied',
  READ_FAILED: 'Read failed',
  MALFORMED_DATA: 'Unrecognized kernel data',
  LIMIT_REACHED: 'Read limit reached',
  TIMEOUT: 'Read timed out',
  PAUSED: 'Paused',
  SOCKET_IDENTITY_UNAVAILABLE: 'Socket identity unavailable',
  PROCESS_NOT_VISIBLE: 'No accessible process match',
  PROCESS_EXITED: 'A process or descriptor changed',
  MULTIPLE_PROCESSES: 'Shared by multiple processes',
  OUTSIDE_REGISTERED_PROJECTS: 'Not inside a registered project',
  REGISTRY_UNAVAILABLE: 'Project registry unavailable',
  PROJECT_ROOT_UNAVAILABLE: 'Registered project folder is unavailable',
  CWD_UNAVAILABLE: 'Could not verify the process working folder',
};

const tableName = { tcp4: 'TCP IPv4', tcp6: 'TCP IPv6', udp4: 'UDP IPv4', udp6: 'UDP IPv6', processes: 'Processes' };
const ownerLabel = { mine: 'Current user', other: 'Other user', unknown: 'Unknown owner' };

type PortEntry = { row: ListenerRow; process?: ProcessAttribution; projectName?: string; reason?: string };
type FeedStatus = { label: string; tone?: 'success' | 'warning' | 'danger'; warning?: string };

export type ServicesFeedState = {
  data?: readonly ServiceDefinition[];
  isPending?: boolean;
  error?: string;
  onRetry?: () => void;
};

export type ServiceRunsState = {
  data?: ServiceRunList;
  error?: string;
  pendingServiceId?: string;
  pendingRunId?: string;
};

export type ProjectScriptsState = {
  data?: ProjectScripts;
  isPending?: boolean;
  error?: string;
};

export type ServiceInspectorTab = 'details' | 'logs';
export type ServicesSurfaceTab = 'owned' | 'ports';

export type ServiceLogsState = {
  snapshotsByRunId?: Readonly<Record<string, ServiceRunLogs | undefined>>;
  loadingEarlier?: boolean;
  error?: string;
  onRetry?: () => void;
  onLoadEarlier?: () => Promise<boolean> | void;
};

export type ServicesInspectorMode =
  | {
      kind: 'service';
      serviceId: string;
      tab?: ServiceInspectorTab;
      logRunId?: string;
      streamFilter?: LogStreamFilter;
      clearedThrough?: number;
    }
  | { kind: 'socket'; socketId: string }
  | { kind: 'create'; projectId?: string }
  | { kind: 'edit'; serviceId: string };

function SampleTime({ time }: { time?: string }) {
  return time ? <time dateTime={time}>{time.slice(0, 19).replace('T', ' ')} UTC</time> : <span>No sample yet</span>;
}

function listenerStatus(feed: Feed<ListenerSnapshot>): FeedStatus {
  if (feed.failure) return {
    label: feed.lastUsable ? 'Listeners stale' : 'Listeners unavailable', tone: 'danger',
    warning: feed.lastUsable ? 'Stale · ' + feed.failure.message : feed.failure.message,
  };
  if (feed.latest && feed.latest.sampledAt !== feed.lastUsable?.sampledAt) return {
    label: feed.lastUsable ? 'Listeners stale' : 'Listeners unavailable', tone: 'danger',
    warning: feed.lastUsable ? 'Stale · Listener data unavailable' : 'Listener data unavailable',
  };
  if (feed.latest?.issues.length || feed.latest?.tables.some(({ status }) => status !== 'complete')) return {
    label: 'Listeners partial', tone: 'warning', warning: 'Partial listener inventory',
  };
  if (!feed.active) return { label: 'Listeners paused' };
  if (!feed.latest) return { label: 'Loading listening ports' };
  if (feed.awaitingFresh) return {
    label: 'Listeners stale', tone: 'warning', warning: 'Stale · Waiting for a fresh sample',
  };
  return { label: 'Listeners live', tone: 'success' };
}

function processStatus(feed: Feed<ProcessSnapshot>): FeedStatus {
  if (feed.failure) return {
    label: feed.latest ? 'Attribution stale' : 'Attribution unavailable', tone: 'danger',
    warning: feed.latest ? 'Stale · ' + feed.failure.message : feed.failure.message,
  };
  if (!feed.active) return { label: 'Attribution paused' };
  if (feed.awaitingFresh || !feed.latest) return { label: 'Sampling processes' };
  if (feed.latest.issues.length) return { label: 'Attribution partial', tone: 'warning' };
  return { label: 'Attribution live', tone: 'success' };
}

function reach(row: ListenerRow) {
  if (row.localAddress === '::1' || row.localAddress.startsWith('127.') ||
      row.localAddress.startsWith('::ffff:127.')) return 'This computer only';
  if (row.isWildcard) return 'Reachable on the network';
  return 'Bound to a network interface';
}

function groupPorts(rows: readonly ListenerRow[], processes: ProcessSnapshot['processes'] | undefined,
  projects: ReadonlyMap<string, string> | undefined, registryFailed: boolean, attributionActive: boolean) {
  const attribution = new Map(processes?.map((process) => [process.id, process]));
  const projectPorts: PortEntry[] = [];
  const myOther: PortEntry[] = [];
  const system: PortEntry[] = [];
  for (const row of rows) {
    const process = attribution.get(row.id);
    if (row.ownerScope !== 'mine') {
      system.push({ row, process, reason: row.ownerScope === 'unknown' ? 'Socket UID unavailable'
        : process?.pid == null ? 'Process belongs to another user or is inaccessible' : undefined });
      continue;
    }
    const projectName = process?.projectId ? projects?.get(process.projectId) : undefined;
    if (projectName !== undefined) {
      projectPorts.push({ row, process, projectName });
      continue;
    }
    const issue = process?.projectMatchReason ?? row.socketIdentityIssue ?? process?.issue;
    const reason = issue ? issueText[issue] : registryFailed ? 'Project registry unavailable'
      : process?.projectId ? (projects ? 'Registered project unavailable' : 'Loading project name')
        : attributionActive ? 'Waiting for process attribution' : 'Process attribution paused';
    myOther.push({ row, process, reason });
  }
  return { projectPorts, myOther, system };
}

function ServiceLifecycleControl({
  service,
  latestRun,
  supervisorAvailable,
  busy,
  primary = false,
  compact = false,
  onStart,
  onStop,
  onForceStop,
}: {
  service: ServiceDefinition;
  latestRun?: ServiceRun;
  supervisorAvailable: boolean;
  busy: boolean;
  primary?: boolean;
  compact?: boolean;
  onStart?: (serviceId: string) => void;
  onStop?: (runId: string) => void;
  onForceStop?: (runId: string) => void;
}) {
  const name = displayPath(service.name);
  const baseClass = compact ? 'button secondary-button service-table-action' : primary ? 'button primary-button' : 'button secondary-button';
  if (latestRun && (latestRun.state === 'starting' || latestRun.state === 'running')) {
    return (
      <button type="button" className={baseClass}
        aria-label={'Stop ' + name}
        disabled={!supervisorAvailable || busy}
        onClick={() => onStop?.(latestRun.runId)}>
        <Square size={13} aria-hidden="true" />Stop
      </button>
    );
  }
  if (latestRun && latestRun.state === 'stopping') {
    if (latestRun.forceStopAvailable) {
      return (
        <button type="button" className={compact ? 'button secondary-button service-table-action service-delete-button' : 'button secondary-button service-delete-button'}
          aria-label={'Force stop ' + name}
          disabled={!supervisorAvailable || busy}
          onClick={() => onForceStop?.(latestRun.runId)}>
          <OctagonAlert size={13} aria-hidden="true" />Force stop
        </button>
      );
    }
    if (latestRun.stopRetryAvailable) {
      return (
        <button type="button" className={baseClass}
          aria-label={'Retry Stop ' + name}
          disabled={!supervisorAvailable || busy}
          onClick={() => onStop?.(latestRun.runId)}>
          <Square size={13} aria-hidden="true" />Retry Stop
        </button>
      );
    }
    return (
      <button type="button" className={baseClass} aria-label={'Stopping ' + name} disabled>
        <Square size={13} aria-hidden="true" />Stopping…
      </button>
    );
  }
  const canStart = service.approvalStatus === 'approved' && supervisorAvailable && !busy;
  return (
    <button type="button" className={baseClass}
      aria-label={'Start ' + name}
      disabled={!canStart}
      title={service.approvalStatus !== 'approved' ? 'Approve this service before starting.' : !supervisorAvailable ? 'Service supervisor unavailable.' : undefined}
      onClick={() => onStart?.(service.id)}>
      <Play size={13} aria-hidden="true" />Start
    </button>
  );
}

function buildServiceColumns({
  runsByService,
  supervisorAvailable,
  pendingServiceId,
  pendingRunId,
  onStart,
  onStop,
  onForceStop,
}: {
  runsByService: ReadonlyMap<string, ServiceRun[]>;
  supervisorAvailable: boolean;
  pendingServiceId?: string;
  pendingRunId?: string;
  onStart?: (serviceId: string) => void;
  onStop?: (runId: string) => void;
  onForceStop?: (runId: string) => void;
}): readonly DataColumn<ServiceDefinition>[] {
  return [
    { id: 'name', label: 'Service', render: (service) => <span>{displayPath(service.name)}</span> },
    {
      id: 'project',
      label: 'Project',
      render: (service) => (
        <span className="service-project-cell">
          <span>{displayPath(service.projectName)}</span>
          {service.relativeCwd && (
            <code className="muted service-cwd-inline"> / {displayPath(service.relativeCwd)}</code>
          )}
        </span>
      ),
    },
    {
      id: 'command',
      label: 'Command',
      render: (service) => (
        <code className="service-command-preview" title={formatCommandPreview(service.executable, service.args)}>
          {formatCommandPreview(service.executable, service.args)}
        </code>
      ),
    },
    {
      id: 'state',
      label: 'State',
      render: (service) => {
        const latestRun = runsByService.get(service.id)?.[0];
        const badge = formatRunStateBadge(latestRun);
        const healthBadge = formatServiceHealthBadge(service, latestRun);
        const approvalMeta = service.approvalStatus !== 'approved'
          ? approvalStatusMeta[service.approvalStatus]
          : null;
        if (!healthBadge && !approvalMeta) {
          return <StatusIndicator label={badge.label} tone={badge.tone} />;
        }
        return (
          <div className="service-state-cell">
            <StatusIndicator label={badge.label} tone={badge.tone} />
            {healthBadge && <StatusIndicator label={healthBadge.label} tone={healthBadge.tone} />}
            {approvalMeta && <StatusIndicator label={approvalMeta.label} tone={approvalMeta.tone} />}
          </div>
        );
      },
    },
    {
      id: 'action',
      label: 'Action',
      render: (service) => {
        const latestRun = runsByService.get(service.id)?.[0];
        const busy = pendingServiceId === service.id || (Boolean(latestRun) && pendingRunId === latestRun?.runId);
        return (
          <ServiceLifecycleControl
            service={service}
            latestRun={latestRun}
            supervisorAvailable={supervisorAvailable}
            busy={busy}
            compact
            onStart={onStart}
            onStop={onStop}
            onForceStop={onForceStop}
          />
        );
      },
    },
  ];
}

const socketColumns: readonly DataColumn<PortEntry>[] = [
  {
    id: 'port',
    label: 'Port',
    render: ({ row }) => (
      <span className="socket-port-cell">
        <span className="tabular">Port {row.localPort}</span>
        <span className="socket-proto muted">{row.protocol.toUpperCase()}</span>
      </span>
    ),
  },
  { id: 'process', label: 'Process', render: ({ process }) => process?.processName ?? 'Unavailable' },
  {
    id: 'scope',
    label: 'Project / Scope',
    render: ({ row, projectName, reason }) => (
      <><span>{projectName ?? ownerLabel[row.ownerScope]}</span>
        {reason && <span className="socket-reason muted" title={reason}>{reason}</span>}</>
    ),
  },
  {
    id: 'exposure',
    label: 'Exposure',
    render: ({ row }) => (
      <span className="socket-exposure-cell">
        <span>{reach(row)}</span>
        <code className="socket-addr muted tabular">{row.localAddress}</code>
      </span>
    ),
  },
];

const SocketGroup = memo(function SocketGroup({ label, rows, open, empty, selectedId, onSelect }: {
  label: string;
  rows: PortEntry[];
  open?: boolean;
  empty: string;
  selectedId: string;
  onSelect: (id: string) => void;
}) {
  return (
    <details className="services-group" open={open || undefined}>
      <summary>{label} <span className="muted tabular">({rows.length})</span></summary>
      {rows.length ? (
        <DataTable label={label} columns={socketColumns} rows={rows} getRowId={({ row }) => row.id}
          selection={{ id: selectedId, onSelect }} />
      ) : <p className="services-empty muted">{empty}</p>}
    </details>
  );
});

function SocketInspector({ entry, owners, onClose }: {
  entry: PortEntry;
  owners: Feed<ProcessSnapshot>;
  onClose: () => void;
}) {
  const { row, process, projectName, reason } = entry;
  const resolved = process?.pid != null;
  const stale = !owners.active || owners.awaitingFresh || Boolean(owners.failure);
  return (
    <InspectorPane label="Technical details" onClose={onClose}>
      <h2>Technical details</h2>
      <p className="socket-inspector-title selectable tabular">Port {row.localPort}</p>
      <dl className="socket-details tabular">
        <dt>Protocol</dt><dd>{row.protocol.toUpperCase()} {row.protocol === 'tcp' ? 'listener' : 'bound socket'}</dd>
        <dt>Address</dt><dd>{row.localAddress} ({row.addressFamily === 'ipv4' ? 'IPv4' : 'IPv6'})</dd>
        <dt>Bind scope</dt><dd>{reach(row)}</dd>
        <dt>Socket inode</dt><dd>{row.inode ?? 'Unavailable'}</dd>
        <dt>Socket UID</dt><dd>{row.ownerUid ?? 'Unavailable'}</dd>
        <dt>Process</dt><dd>{process?.processName ?? 'Unavailable'}{resolved && ' · PID ' + process.pid}</dd>
        <dt>Process status</dt><dd>{process?.issue ? issueText[process.issue]
          : resolved ? (stale ? 'Last verified' : 'Resolved') : 'Unavailable'}</dd>
        <dt>Attribution</dt><dd>{projectName ?? ownerLabel[row.ownerScope]}</dd>
        <dt>Attribution reason</dt><dd>{reason ?? (projectName !== undefined ? 'Verified registered project' : 'Unavailable')}</dd>
      </dl>
    </InspectorPane>
  );
}

function inferUnavailableReason(
  run: ServiceRun | undefined,
  supervisorAvailable: boolean,
  explicit: LogUnavailableReason | null,
): LogUnavailableReason | null {
  if (explicit) return explicit;
  if (!supervisorAvailable) return 'supervisorUnavailable';
  if (run?.outcomeReason === 'app_restarted') return 'previousSession';
  if (run?.outcomeReason === 'left_running_on_exit') return 'leftRunning';
  return 'evicted';
}

function formatRunOptionLabel(run: ServiceRun, isLatest: boolean): string {
  const badge = formatRunStateBadge(run);
  const stamp = run.startedAt.length >= 19 ? `${run.startedAt.slice(11, 19)} UTC` : run.startedAt;
  return `${run.runId.slice(0, 8)} · ${badge.label} · ${stamp}${isLatest ? ' (latest)' : ''}`;
}

function ServiceInspector({
  service,
  serviceRuns = [],
  supervisorAvailable = true,
  supervisorIssue,
  activeTab = 'details',
  pinnedLogRunId = null,
  initialStreamFilter = 'all',
  initialClearedThrough = 0,
  logs,
  pending,
  lifecycleBusy = false,
  feedback,
  error,
  focusRequest = null,
  onConsumeFocusRequest,
  onLogFollowChange,
  onSelectTab,
  onSelectLogRun,
  onStart,
  onStop,
  onForceStop,
  onApprove,
  onEdit,
  onDelete,
  onClose,
}: {
  service: ServiceDefinition;
  serviceRuns?: readonly ServiceRun[];
  supervisorAvailable?: boolean;
  supervisorIssue?: string | null;
  activeTab?: ServiceInspectorTab;
  pinnedLogRunId?: string | null;
  initialStreamFilter?: LogStreamFilter;
  initialClearedThrough?: number;
  logs?: ServiceLogsState;
  pending?: boolean;
  lifecycleBusy?: boolean;
  feedback?: string;
  error?: string;
  focusRequest?: 'edit' | 'inspector' | null;
  onConsumeFocusRequest?: () => void;
  onLogFollowChange?: (runId: string, paused: boolean) => void;
  onSelectTab?: (tab: ServiceInspectorTab, logRunId?: string | null) => void;
  onSelectLogRun?: (runId: string | null) => void;
  onStart?: (serviceId: string) => void;
  onStop?: (runId: string) => void;
  onForceStop?: (runId: string) => void;
  onApprove?: (serviceId: string) => void;
  onEdit?: (service: ServiceDefinition) => void;
  onDelete?: (serviceId: string) => void;
  onClose: () => void;
}) {
  const tabIdPrefix = useId();
  const topRef = useRef<HTMLDivElement>(null);
  const editButtonRef = useRef<HTMLButtonElement>(null);
  const detailsTabRef = useRef<HTMLButtonElement>(null);
  const logsTabRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (!focusRequest) return;
    onConsumeFocusRequest?.();
    if (focusRequest === 'edit' && editButtonRef.current && !editButtonRef.current.disabled) {
      editButtonRef.current.focus({ preventScroll: true });
      return;
    }
    topRef.current?.closest<HTMLElement>('.inspector-pane')?.focus({ preventScroll: true });
  }, [focusRequest, onConsumeFocusRequest]);

  const meta = approvalStatusMeta[service.approvalStatus];
  const latestRun = serviceRuns[0];
  const latestBadge = formatRunStateBadge(latestRun);
  const healthBadge = formatServiceHealthBadge(service, latestRun);
  const healthDetail = describeServiceHealth(service, latestRun);
  const activeRun = Boolean(latestRun && isActiveRunState(latestRun.state));
  const hasRootMismatch =
    service.manifestSource === 'package.json' &&
    (service.relativeCwd !== '' ||
      !service.manifestScriptName ||
      !matchesTrackedScriptCommand(service.executable, service.args, service.manifestScriptName));
  const canDirectApprove = service.approvalStatus !== 'approved' && !hasRootMismatch;
  const controlsDisabled = Boolean(pending || lifecycleBusy);
  const latestReason = latestRun
    ? formatOutcomeReason(latestRun.outcomeReason, latestRun.signal)
    : null;

  const pinnedRun = pinnedLogRunId
    ? serviceRuns.find((entry) => entry.runId === pinnedLogRunId)
    : undefined;
  const selectedLogRun = pinnedRun ?? latestRun;
  const selectedLogRunActive = Boolean(selectedLogRun && isActiveRunState(selectedLogRun.state));
  const isPinnedToOlderRun = Boolean(
    pinnedRun && latestRun && pinnedRun.runId !== latestRun.runId,
  );
  const liveRunAvailableWhilePinned = Boolean(isPinnedToOlderRun && activeRun);

  const currentRunId = selectedLogRun?.runId ?? '';
  const [streamFilter, setStreamFilter] = useState<LogStreamFilter>(initialStreamFilter);
  const [followByRun, setFollowByRun] = useState<Record<string, boolean>>({});
  const [pausedEndSeqByRun, setPausedEndSeqByRun] = useState<Record<string, number | undefined>>({});
  const [renderLimitByRun, setRenderLimitByRun] = useState<Record<string, number>>({});
  const [clearedThroughByRun, setClearedThroughByRun] = useState<Record<string, number>>(() =>
    currentRunId && initialClearedThrough > 0 ? { [currentRunId]: initialClearedThrough } : {},
  );
  const [seenSeqByRun, setSeenSeqByRun] = useState<Record<string, number>>({});

  const follow = currentRunId
    ? (followByRun[currentRunId] ?? selectedLogRunActive)
    : false;
  const renderLimit = currentRunId
    ? (renderLimitByRun[currentRunId] ?? DEFAULT_RENDERED_LOG_LINES)
    : DEFAULT_RENDERED_LOG_LINES;
  const clearedThrough = currentRunId ? (clearedThroughByRun[currentRunId] ?? 0) : 0;

  const snapshot = currentRunId ? logs?.snapshotsByRunId?.[currentRunId] : undefined;
  const latestAvailableSequence =
    snapshot?.status === 'available' && snapshot.entries.length > 0
      ? snapshot.entries[snapshot.entries.length - 1].sequence
      : 0;
  const latestServerSequence =
    snapshot?.status === 'available' ? snapshot.lastSequence : 0;
  const latestSeenTarget = Math.max(latestAvailableSequence, latestServerSequence);

  useEffect(() => {
    if (!currentRunId || !follow || latestSeenTarget === 0) return;
    setSeenSeqByRun((previous) =>
      previous[currentRunId] === latestSeenTarget
        ? previous
        : { ...previous, [currentRunId]: latestSeenTarget },
    );
  }, [currentRunId, follow, latestSeenTarget]);

  const setFollow = useCallback(
    (next: boolean) => {
      if (!currentRunId) return;
      setFollowByRun((previous) => ({ ...previous, [currentRunId]: next }));
      onLogFollowChange?.(currentRunId, !next);
      if (next) {
        setPausedEndSeqByRun((previous) =>
          previous[currentRunId] === undefined
            ? previous
            : { ...previous, [currentRunId]: undefined },
        );
        setRenderLimitByRun((previous) => ({
          ...previous,
          [currentRunId]: DEFAULT_RENDERED_LOG_LINES,
        }));
        if (latestSeenTarget > 0) {
          setSeenSeqByRun((previous) => ({
            ...previous,
            [currentRunId]: latestSeenTarget,
          }));
        }
      } else if (latestAvailableSequence > 0) {
        setPausedEndSeqByRun((previous) =>
          previous[currentRunId] !== undefined
            ? previous
            : { ...previous, [currentRunId]: latestAvailableSequence },
        );
        setSeenSeqByRun((previous) =>
          previous[currentRunId] !== undefined
            ? previous
            : { ...previous, [currentRunId]: latestAvailableSequence },
        );
      }
    },
    [currentRunId, latestAvailableSequence, latestSeenTarget, onLogFollowChange],
  );

  const logComputation = useMemo(() => {
    if (!selectedLogRun) {
      return {
        viewerState: { kind: 'noRuns' } as LogViewerState,
        clearedCount: 0,
        canClear: false,
        unreadBelow: 0,
      };
    }
    if (!supervisorAvailable && !snapshot) {
      return {
        viewerState: {
          kind: 'unavailable',
          message: formatLogUnavailableMessage('supervisorUnavailable'),
        } as LogViewerState,
        clearedCount: 0,
        canClear: false,
        unreadBelow: 0,
      };
    }
    if (!snapshot) {
      if (logs?.error) {
        return {
          viewerState: { kind: 'error', message: logs.error, onRetry: logs.onRetry } as LogViewerState,
          clearedCount: 0,
          canClear: false,
          unreadBelow: 0,
        };
      }
      return {
        viewerState: { kind: 'loading' } as LogViewerState,
        clearedCount: 0,
        canClear: false,
        unreadBelow: 0,
      };
    }
    if (snapshot.status === 'unavailable') {
      return {
        viewerState: {
          kind: 'unavailable',
          message: formatLogUnavailableMessage(
            inferUnavailableReason(selectedLogRun, supervisorAvailable, snapshot.unavailableReason),
          ),
        } as LogViewerState,
        clearedCount: 0,
        canClear: false,
        unreadBelow: 0,
      };
    }

    const allEntries = snapshot.entries;
    if (allEntries.length === 0) {
      return {
        viewerState: { kind: 'empty', activeRun: selectedLogRunActive } as LogViewerState,
        clearedCount: 0,
        canClear: false,
        unreadBelow: 0,
      };
    }

    const uncleared =
      clearedThrough > 0
        ? allEntries.filter((entry) => entry.sequence > clearedThrough)
        : allEntries;
    const clearedCount = allEntries.length - uncleared.length;
    const filtered =
      streamFilter === 'all'
        ? uncleared
        : uncleared.filter((entry) => entry.stream === streamFilter);
    const { shown, hiddenEarlierCount, unreadBelow } = sliceRenderedLogWindow(filtered, {
      renderLimit,
      follow,
      pausedEndSeq: pausedEndSeqByRun[currentRunId],
      seenSeq: seenSeqByRun[currentRunId],
      latestAvailableSequence,
      latestServerSequence,
      maxCachedSequence: Math.max(latestAvailableSequence, clearedThrough),
    });

    return {
      viewerState: {
        kind: 'ready',
        entries: shown,
        copyEntries: filtered,
        totalFilteredCount: filtered.length,
        totalRetainedCount: allEntries.length,
        hiddenEarlierCount,
        activeRun: selectedLogRunActive,
      } as LogViewerState,
      clearedCount,
      canClear: uncleared.length > 0,
      unreadBelow,
    };
  }, [
    clearedThrough,
    currentRunId,
    follow,
    latestAvailableSequence,
    latestServerSequence,
    logs?.error,
    logs?.onRetry,
    pausedEndSeqByRun,
    renderLimit,
    seenSeqByRun,
    selectedLogRun,
    selectedLogRunActive,
    snapshot,
    streamFilter,
    supervisorAvailable,
  ]);

  function onTabKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (
      event.key !== 'ArrowLeft' &&
      event.key !== 'ArrowRight' &&
      event.key !== 'Home' &&
      event.key !== 'End'
    ) {
      return;
    }
    event.preventDefault();
    const nextTab: ServiceInspectorTab =
      event.key === 'Home'
        ? 'details'
        : event.key === 'End'
          ? 'logs'
          : activeTab === 'details'
            ? 'logs'
            : 'details';
    onSelectTab?.(nextTab);
    (nextTab === 'details' ? detailsTabRef.current : logsTabRef.current)?.focus();
  }

  const detailsTabId = `${tabIdPrefix}-tab-details`;
  const logsTabId = `${tabIdPrefix}-tab-logs`;
  const panelId = `${tabIdPrefix}-panel`;

  return (
    <InspectorPane
      label={'Service details for ' + displayPath(service.name)}
      layout={activeTab === 'logs' ? 'fill' : 'scroll'}
      onClose={onClose}
    >
      <div ref={topRef} className="service-inspector-top">
        <div className="service-inspector-header">
          <h2>{displayPath(service.name)}</h2>
          <p className="muted">{displayPath(service.projectName)}</p>
          <div className="service-inspector-badges">
            <StatusIndicator label={meta.label} tone={meta.tone} />
            <StatusIndicator label={latestBadge.label} tone={latestBadge.tone} />
            {healthBadge && <StatusIndicator label={healthBadge.label} tone={healthBadge.tone} />}
          </div>
        </div>

        <div className="service-inspector-actions">
          <ServiceLifecycleControl
            service={service}
            latestRun={latestRun}
            supervisorAvailable={supervisorAvailable}
            busy={controlsDisabled}
            primary={service.approvalStatus === 'approved'}
            onStart={onStart}
            onStop={onStop}
            onForceStop={onForceStop}
          />
          {canDirectApprove && (
            <button type="button" className="button primary-button" disabled={controlsDisabled || activeRun}
              onClick={() => onApprove?.(service.id)}>Review &amp; approve</button>
          )}
          <button ref={editButtonRef} type="button" className={hasRootMismatch ? 'button primary-button' : 'button secondary-button'}
            disabled={controlsDisabled || activeRun}
            title={activeRun ? 'Stop the active service run before editing.' : undefined}
            onClick={() => onEdit?.(service)}>
            {hasRootMismatch ? 'Edit to resolve' : 'Edit'}
          </button>
          <button type="button" className="button secondary-button service-delete-button"
            disabled={controlsDisabled || activeRun}
            title={activeRun ? 'Stop the active service run before deleting.' : undefined}
            onClick={() => onDelete?.(service.id)}>
            <Trash2 size={14} aria-hidden="true" />Delete
          </button>
        </div>

        <div className="service-inspector-tabs" role="tablist" aria-label="Service inspector view" onKeyDown={onTabKeyDown}>
          <button
            ref={detailsTabRef}
            id={detailsTabId}
            type="button"
            role="tab"
            className="service-inspector-tab"
            aria-selected={activeTab === 'details'}
            aria-controls={panelId}
            tabIndex={activeTab === 'details' ? 0 : -1}
            onClick={() => onSelectTab?.('details')}
          >
            Details
          </button>
          <button
            ref={logsTabRef}
            id={logsTabId}
            type="button"
            role="tab"
            className="service-inspector-tab"
            aria-selected={activeTab === 'logs'}
            aria-controls={panelId}
            tabIndex={activeTab === 'logs' ? 0 : -1}
            onClick={() => onSelectTab?.('logs')}
          >
            Logs
          </button>
        </div>

        {!supervisorAvailable && (
          <div className="service-supervisor-banner">
            <CapabilityBanner title={supervisorIssue ?? 'Service supervisor is unavailable.'} tone="warning" />
          </div>
        )}

        {feedback && <p className="service-form-feedback" role="status">{feedback}</p>}
        {error && <p className="service-form-error" role="alert">{error}</p>}
      </div>

      {activeTab === 'logs' ? (
        <div
          id={panelId}
          role="tabpanel"
          aria-labelledby={logsTabId}
          className="service-inspector-logs-panel"
        >
          <LogViewer
            label={`Logs for ${displayPath(service.name)}`}
            state={logComputation.viewerState}
            streamFilter={streamFilter}
            onStreamFilterChange={setStreamFilter}
            follow={follow}
            onFollowChange={setFollow}
            canFollow={selectedLogRunActive}
            unreadBelowCount={logComputation.unreadBelow}
            onJumpToLatest={() => setFollow(true)}
            hasMoreBefore={Boolean(snapshot?.status === 'available' && snapshot.hasMoreBefore)}
            loadingEarlier={Boolean(logs?.loadingEarlier)}
            canLoadMoreServer={Boolean(
              snapshot?.status === 'available' &&
                snapshot.entries.length < MAX_CLIENT_LOG_ENTRIES &&
                clearedThrough === 0,
            )}
            earlierCachedStep={DEFAULT_RENDERED_LOG_LINES}
            onShowEarlierCached={() => {
              if (!currentRunId) return;
              setFollow(false);
              setRenderLimitByRun((previous) => ({
                ...previous,
                [currentRunId]: Math.min(
                  MAX_CLIENT_LOG_ENTRIES,
                  (previous[currentRunId] ?? DEFAULT_RENDERED_LOG_LINES) + DEFAULT_RENDERED_LOG_LINES,
                ),
              }));
            }}
            onLoadEarlierServer={() => {
              if (!currentRunId) return;
              setFollow(false);
              setRenderLimitByRun((previous) => ({
                ...previous,
                [currentRunId]: Math.min(
                  MAX_CLIENT_LOG_ENTRIES,
                  (previous[currentRunId] ?? DEFAULT_RENDERED_LOG_LINES) + EARLIER_LOG_FETCH_LIMIT,
                ),
              }));
              void logs?.onLoadEarlier?.();
            }}
            clearedCount={logComputation.clearedCount}
            canClear={logComputation.canClear}
            onClearView={() => {
              if (!currentRunId || !snapshot || snapshot.status !== 'available') return;
              setPausedEndSeqByRun((previous) =>
                previous[currentRunId] === undefined
                  ? previous
                  : { ...previous, [currentRunId]: undefined },
              );
              setSeenSeqByRun((previous) => ({
                ...previous,
                [currentRunId]: snapshot.lastSequence,
              }));
              setClearedThroughByRun((previous) => ({
                ...previous,
                [currentRunId]: snapshot.lastSequence,
              }));
            }}
            onRestoreCleared={() => {
              if (!currentRunId) return;
              setClearedThroughByRun((previous) => ({ ...previous, [currentRunId]: 0 }));
            }}
            droppedLines={snapshot?.status === 'available' ? snapshot.droppedLines : 0}
            droppedBytes={snapshot?.status === 'available' ? snapshot.droppedBytes : 0}
            maxBytes={snapshot?.status === 'available' ? snapshot.maxBytes : 1_048_576}
            truncatedLines={snapshot?.status === 'available' ? snapshot.truncatedLines : 0}
            redactedCount={snapshot?.status === 'available' ? snapshot.redactedCount : 0}
            gapBeforeCursor={Boolean(snapshot?.status === 'available' && snapshot.gapBeforeCursor)}
            staleError={snapshot ? logs?.error : undefined}
            headerSlot={
              serviceRuns.length > 0 ? (
                <>
                  <label className="log-run-selector">
                    <span>Run</span>
                    <select
                      aria-label="Select service run"
                      value={selectedLogRun?.runId ?? ''}
                      onChange={(event) => {
                        const chosen = event.target.value;
                        onSelectLogRun?.(chosen === latestRun?.runId ? null : chosen);
                      }}
                    >
                      {serviceRuns.map((run, idx) => (
                        <option key={run.runId} value={run.runId}>
                          {formatRunOptionLabel(run, idx === 0)}
                        </option>
                      ))}
                    </select>
                  </label>
                  {liveRunAvailableWhilePinned && (
                    <div className="log-viewer-live-notice" role="status">
                      <span>Active run in progress</span>
                      <button
                        type="button"
                        className="button secondary-button log-toolbar-button"
                        onClick={() => onSelectLogRun?.(null)}
                      >
                        Switch to live run
                      </button>
                    </div>
                  )}
                </>
              ) : undefined
            }
          />
        </div>
      ) : (
        <div
          id={panelId}
          role="tabpanel"
          aria-labelledby={detailsTabId}
          className="service-inspector-details-panel"
        >
          {activeRun && (
            <p className="muted" role="status">Stop this service before editing or deleting its definition.</p>
          )}

          {latestRun?.state === 'stopping' && (
            <section className="service-lifecycle-notice" aria-label="Stop status">
              <h3><OctagonAlert size={14} aria-hidden="true" /> {latestRun.outcomeReason === 'sigkill_sent_cleanup_pending' ||
                latestRun.outcomeReason === 'job_terminate_sent_cleanup_pending'
                ? 'Waiting for process group cleanup'
                : latestRun.outcomeReason === 'exited_pending_reconciliation'
                ? 'Reconciling exited service'
                : latestRun.stopRetryAvailable
                ? 'Stop signal could not be sent'
                : latestRun.outcomeReason === 'liveness_uncertain'
                ? 'Process group liveness uncertain'
                : latestRun.forceStopAvailable ? 'Graceful stop timed out' : 'Stopping service'}</h3>
              <p className="selectable">
                {latestRun.outcomeReason === 'sigkill_sent_cleanup_pending'
                  ? 'SIGKILL was sent to the process group. Waiting for all owned processes to exit cleanup.'
                  : latestRun.outcomeReason === 'job_terminate_sent_cleanup_pending'
                  ? 'Job Object termination was sent to the process group. Waiting for all owned processes to exit cleanup.'
                  : latestRun.outcomeReason === 'exited_pending_reconciliation'
                  ? 'The process group had already exited before the stop signal could be sent. Waiting for final exit reconciliation.'
                  : latestRun.stopRetryAvailable
                  ? 'DevOS retained supervision of this process group, but the previous stop signal could not be delivered. Use Retry Stop to send SIGTERM and start the 5-second graceful stop deadline.'
                  : latestRun.outcomeReason === 'liveness_uncertain'
                  ? (latestRun.forceStopAvailable
                    ? 'Process group liveness could not be verified and the graceful stop deadline has elapsed. DevOS kept supervision active; use Force stop to send SIGKILL if needed.'
                    : 'Process group liveness could not be verified. DevOS kept supervision active while waiting for the 5-second graceful stop deadline.')
                  : latestRun.forceStopAvailable
                  ? 'The service did not exit after the 5-second graceful stop timeout. Use Force stop to confirm sending SIGKILL to its process group.'
                  : 'Waiting for the service process group to exit after SIGTERM…'}
              </p>
            </section>
          )}

          {healthDetail?.kind === 'unhealthy' && (
            <section
              className="service-lifecycle-notice"
              data-tone={healthDetail.tone}
              aria-label="Health check status"
            >
              <h3><OctagonAlert size={14} aria-hidden="true" /> {healthDetail.title}</h3>
              <p className="selectable">{healthDetail.detail}</p>
              <p className="muted tabular selectable">
                Consecutive failures: {healthDetail.consecutiveFailures}
                {healthDetail.checkedAt && <> · Last checked <SampleTime time={healthDetail.checkedAt} /></>}
                {healthDetail.degraded && healthDetail.lastHealthyAt && (
                  <> · Degraded · Last healthy <SampleTime time={healthDetail.lastHealthyAt} /></>
                )}
              </p>
            </section>
          )}

          {latestRun?.escapedDescendantsWarning && (
            <section className="service-drift-box" aria-label="Escaped descendants warning">
              <h3><ShieldAlert size={14} aria-hidden="true" /> Escaped descendants detected</h3>
              <p className="selectable">
                One or more child processes left this service’s process group (for example via setsid) and may still be running outside DevOS supervision.
              </p>
            </section>
          )}

          {service.approvalStatus === 'scriptChanged' && service.scriptDrift && (
            <section className="service-drift-box" aria-label="Script change detected">
              <h3><ShieldAlert size={14} aria-hidden="true" /> Script changed since approval</h3>
              <p className="muted">
                {service.manifestScriptName
                  ? `The script hash covers package.json scripts.${displayPath(service.manifestScriptName)} and any pre${displayPath(service.manifestScriptName)}/post${displayPath(service.manifestScriptName)} lifecycle hooks, not imported files or dependencies.`
                  : 'The script hash covers the package.json script and any pre/post lifecycle hooks, not imported files or dependencies.'}
              </p>
              {service.scriptDrift.previewIdentical && (
                <p className="muted">
                  The 1,024-character preview matches, so the change occurs later in the script. Open Review &amp; approve to inspect the complete current script.
                </p>
              )}
              <dl className="socket-details">
                <dt>Approved script preview</dt>
                <dd className="selectable"><code>{service.scriptDrift.approvedScript}</code></dd>
                <dt>Current script preview</dt>
                <dd className="selectable"><code>{service.scriptDrift.currentScript}</code></dd>
              </dl>
            </section>
          )}

          {service.approvalStatus !== 'approved' && service.approvalStatus !== 'scriptChanged' && (
            <section className="service-drift-box" aria-label="Approval notice">
              <h3><ShieldAlert size={14} aria-hidden="true" /> {meta.label}</h3>
              <p className="selectable">
                {hasRootMismatch
                  ? 'Tracked package.json scripts must run in the registered project root (.). Edit this service to use the project root or convert it to a manual command before approval.'
                  : meta.detail}
              </p>
              {service.approvedScriptPreview && (
                <p className="muted selectable">Previously approved script preview: <code>{service.approvedScriptPreview}</code></p>
              )}
            </section>
          )}

          <dl className="socket-details tabular">
            <dt>Approval</dt>
            <dd>{meta.label} · <SampleTime time={service.approvedAt} /></dd>
            {latestRun && (
              <>
                <dt>Run state</dt>
                <dd>{latestBadge.label} · <SampleTime time={latestRun.startedAt} /></dd>
                {latestRun.endedAt && (
                  <>
                    <dt>Run ended</dt>
                    <dd><SampleTime time={latestRun.endedAt} /></dd>
                  </>
                )}
                {latestRun.exitCode !== null && (
                  <>
                    <dt>Exit code</dt>
                    <dd>{latestRun.exitCode}</dd>
                  </>
                )}
                {latestRun.signal !== null && (
                  <>
                    <dt>Signal</dt>
                    <dd>{latestRun.signal}</dd>
                  </>
                )}
                {latestReason && (
                  <>
                    <dt>Outcome</dt>
                    <dd className="selectable">{latestReason}</dd>
                  </>
                )}
              </>
            )}
            <dt>Resolved executable</dt>
            <dd className="selectable">{service.resolvedExecutable ? displayPath(service.resolvedExecutable) : 'Unavailable'}</dd>
            <dt>Executable</dt>
            <dd className="selectable">{displayPath(service.executable)}</dd>
            <dt>Arguments</dt>
            <dd className="selectable">{service.args.length
              ? service.args.map((arg, idx) => `[${idx}] ${displayPath(arg)}`).join(' ')
              : 'None'}</dd>
            <dt>Working folder</dt>
            <dd className="selectable">{displayPath(service.verifiedCwd)}</dd>
            <dt>Health URL</dt>
            <dd className="selectable">{service.healthUrl ? displayPath(service.healthUrl) : 'Not configured'}</dd>
            {healthDetail && (
              <>
                <dt>Health check</dt>
                {healthDetail.kind === 'inactive' ? (
                  <dd className="muted">Inactive (probed while service is running)</dd>
                ) : healthDetail.kind === 'checking' ? (
                  <dd>Checking… · awaiting first response</dd>
                ) : healthDetail.kind === 'healthy' ? (
                  <dd className="selectable">
                    Healthy
                    {healthDetail.httpStatus !== null && ` · HTTP ${healthDetail.httpStatus}`}
                    {healthDetail.latencyMs !== null && ` · ${healthDetail.latencyMs} ms`}
                    {' · Last checked '}
                    <SampleTime time={healthDetail.checkedAt ?? undefined} />
                  </dd>
                ) : (
                  <dd className="selectable">
                    {healthDetail.reasonSummary}
                    {` · ${healthDetail.consecutiveFailures} ${healthDetail.consecutiveFailures === 1 ? 'failure' : 'failures'}`}
                    {' · Last checked '}
                    <SampleTime time={healthDetail.checkedAt ?? undefined} />
                    {healthDetail.lastHealthyAt && (
                      <> · Last healthy <SampleTime time={healthDetail.lastHealthyAt} /></>
                    )}
                  </dd>
                )}
              </>
            )}
            <dt>Script tracking</dt>
            <dd className="selectable">{service.manifestSource && service.manifestScriptName
              ? `${service.manifestSource} · scripts.${displayPath(service.manifestScriptName)}`
              : 'Manual command'}</dd>
            <dt>Environment</dt>
            <dd>{service.envPreview.passedNames.length} passed · {service.envPreview.filteredCount} filtered (values never shown; .env files not read)</dd>
          </dl>

          <details className="service-env-section inspector-disclosure" aria-label="Passed environment variable names">
            <summary>Environment variable names passed ({service.envPreview.passedNames.length})</summary>
            <div className="inspector-disclosure-body">
              <div className="service-env-names selectable">
                <code>{service.envPreview.passedNames.length ? service.envPreview.passedNames.join(', ') : '(none)'}</code>
              </div>
            </div>
          </details>

          <section className="service-env-section" aria-label="Recent runs">
            <h3>Recent runs</h3>
            {serviceRuns.length === 0 ? (
              <p className="muted">No runs recorded yet.</p>
            ) : (
              <ul className="service-runs-list tabular">
                {serviceRuns.map((run, idx) => {
                  const badge = formatRunStateBadge(run);
                  const reason = formatOutcomeReason(run.outcomeReason, run.signal);
                  return (
                    <li className="service-run-item" key={run.runId}>
                      <div className="service-run-head">
                        <div className="service-run-identity">
                          <code className="selectable">{run.runId.slice(0, 8)}</code>
                          <StatusIndicator label={badge.label} tone={badge.tone} />
                        </div>
                        <button
                          type="button"
                          className="button secondary-button log-toolbar-button"
                          aria-label={`Logs for run ${run.runId.slice(0, 8)}`}
                          onClick={() => onSelectTab?.('logs', idx === 0 ? null : run.runId)}
                        >
                          <FileText size={12} aria-hidden="true" />
                          <span>Logs</span>
                        </button>
                      </div>
                      <div className="service-run-meta muted">
                        <span>Started <SampleTime time={run.startedAt} /></span>
                        {run.endedAt && <span>Ended <SampleTime time={run.endedAt} /></span>}
                        {run.exitCode !== null && <span>Exit {run.exitCode}</span>}
                        {run.signal !== null && <span>Signal {run.signal}</span>}
                        {reason && <span className="selectable">{reason}</span>}
                        {run.escapedDescendantsWarning && <span>Escaped descendants detected</span>}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </section>
        </div>
      )}
    </InspectorPane>
  );
}

function ServiceFormInspector({
  mode,
  existing,
  projects,
  scripts,
  selectedProjectId,
  onSelectProject,
  pending,
  feedback,
  error,
  onSubmitCreate,
  onSubmitUpdate,
  onCancel,
}: {
  mode: 'create' | 'edit';
  existing?: ServiceDefinition;
  projects: readonly Project[];
  scripts?: ProjectScriptsState;
  selectedProjectId: string;
  onSelectProject: (projectId: string) => void;
  pending?: boolean;
  feedback?: string;
  error?: string;
  onSubmitCreate?: (input: CreateServiceInput) => void;
  onSubmitUpdate?: (input: UpdateServiceInput) => void;
  onCancel: () => void;
}) {
  const [name, setName] = useState(existing?.name ?? '');
  const [executable, setExecutable] = useState(existing?.executable ?? '');
  const [args, setArgs] = useState<string[]>(existing?.args ?? []);
  const [relativeCwd, setRelativeCwd] = useState(existing?.relativeCwd ?? '');
  const [healthUrl, setHealthUrl] = useState(existing?.healthUrl ?? '');
  const [trackedScriptName, setTrackedScriptName] = useState<string | null>(
    existing?.manifestSource === 'package.json' ? existing.manifestScriptName : null,
  );
  const [convertedFromScript, setConvertedFromScript] = useState<string | null>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const projectSelectRef = useRef<HTMLSelectElement>(null);
  const nameInputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (mode === 'create' && projectSelectRef.current && !projectSelectRef.current.disabled) {
      projectSelectRef.current.focus({ preventScroll: true });
      return;
    }
    if (nameInputRef.current && !nameInputRef.current.disabled) {
      nameInputRef.current.focus({ preventScroll: true });
      return;
    }
    headingRef.current?.focus({ preventScroll: true });
  }, [mode]);

  const project = projects.find((entry) => entry.id === selectedProjectId);
  const trackedSubdirMismatch = hasTrackedSubdirectoryMismatch(trackedScriptName, relativeCwd);
  const nameOnly = Boolean(
    mode === 'edit' && existing && !trackedSubdirMismatch && isNameOnlyServiceEdit(existing, {
      name, executable, args, relativeCwd, healthUrl, trackedScriptName,
    }),
  );

  function applySuggestion(scriptName: string, suggestedExec: string, suggestedArgs: string[]) {
    if (!name.trim()) setName(scriptName);
    setExecutable(suggestedExec);
    setArgs([...suggestedArgs]);
    setRelativeCwd('');
    setTrackedScriptName(scriptName);
    setConvertedFromScript(null);
  }

  function updateCommand(nextExecutable: string, nextArgs: string[]) {
    setExecutable(nextExecutable);
    setArgs(nextArgs);
    if (trackedScriptName && !matchesTrackedScriptCommand(nextExecutable, nextArgs, trackedScriptName)) {
      setConvertedFromScript(trackedScriptName);
      setTrackedScriptName(null);
    }
  }

  function convertToManual() {
    if (!trackedScriptName) return;
    setConvertedFromScript(trackedScriptName);
    setTrackedScriptName(null);
  }

  function handleSubmit(event: React.FormEvent) {
    event.preventDefault();
    if (pending) return;
    const trimmedHealth = healthUrl.trim();
    const normalizedHealth = trimmedHealth ? trimmedHealth : null;
    const manifestSource = trackedScriptName ? 'package.json' as const : null;

    if (mode === 'create') {
      if (!selectedProjectId) return;
      onSubmitCreate?.({
        projectId: selectedProjectId,
        name,
        executable,
        args,
        relativeCwd,
        healthUrl: normalizedHealth,
        manifestSource,
        manifestScriptName: trackedScriptName,
        convertedFromScript,
      });
    } else if (existing) {
      onSubmitUpdate?.({
        serviceId: existing.id,
        name,
        executable,
        args,
        relativeCwd,
        healthUrl: normalizedHealth,
        manifestSource,
        manifestScriptName: trackedScriptName,
      });
    }
  }

  return (
    <InspectorPane label={mode === 'create' ? 'Add service definition' : 'Edit service definition'} onClose={onCancel}>
      <h2 ref={headingRef} tabIndex={-1}>{mode === 'create' ? 'Add service definition' : 'Edit service definition'}</h2>

      <form className="service-form" onSubmit={handleSubmit}>
        <label className="service-field">
          <span>Project</span>
          {mode === 'create' ? (
            <select ref={projectSelectRef} value={selectedProjectId} disabled={pending || !projects.length}
              onChange={(event) => {
                onSelectProject(event.target.value);
                setTrackedScriptName(null);
                setConvertedFromScript(null);
              }}>
              {projects.length === 0 && <option value="">No registered projects</option>}
              {projects.map((item) => (
                <option key={item.id} value={item.id}>{displayPath(item.name)}</option>
              ))}
            </select>
          ) : (
            <input type="text" value={displayPath(existing?.projectName ?? project?.name ?? '')} readOnly />
          )}
        </label>

        {mode === 'create' && selectedProjectId && (
          <section className="service-suggestions" aria-label="Suggested scripts from package.json">
            <div className="service-suggestions-head">
              <h3>Suggested scripts</h3>
              {scripts?.data && (
                <span className="muted tabular">
                  Runner: <code>{scripts.data.runner}</code> ({scripts.data.runnerSource})
                </span>
              )}
            </div>
            {scripts?.isPending && <p className="muted" role="status">Reading package.json…</p>}
            {scripts?.error && <p className="service-form-error" role="alert">{scripts.error}</p>}
            {scripts?.data && scripts.data.status !== 'available' && (
              <p className="muted">{manifestStatusText[scripts.data.status]}</p>
            )}
            {scripts?.data && scripts.data.status === 'available' && scripts.data.suggestions.length === 0 && (
              <p className="muted">No scripts found in package.json. Enter a command manually below.</p>
            )}
            {scripts?.data && scripts.data.truncated && (
              <p className="muted">Showing the first 128 scripts from package.json.</p>
            )}
            {scripts?.data && scripts.data.suggestions.length > 0 && (
              <ul className="service-suggestion-list">
                {scripts.data.suggestions.map((suggestion) => {
                  const active = trackedScriptName === suggestion.scriptName;
                  return (
                    <li key={suggestion.scriptName}>
                      <button type="button" className="service-suggestion-button"
                        data-active={active || undefined} disabled={pending}
                        onClick={() => applySuggestion(
                          suggestion.scriptName,
                          suggestion.suggestedExecutable,
                          suggestion.suggestedArgs,
                        )}>
                        <span className="service-suggestion-name">{suggestion.scriptDisplayName}</span>
                        <code className="service-suggestion-cmd muted">{suggestion.scriptDisplay}</code>
                      </button>
                    </li>
                  );
                })}
              </ul>
            )}
          </section>
        )}

        <label className="service-field">
          <span>Service name</span>
          <input ref={nameInputRef} type="text" required maxLength={80} placeholder="Frontend dev server" value={name}
            disabled={pending} onChange={(event) => setName(event.target.value)} />
        </label>

        {trackedScriptName && (
          <div className="service-tracking-banner">
            <p>Tracking <code>package.json</code> · <code>scripts.{displayPath(trackedScriptName)}</code></p>
            <button type="button" className="button secondary-button" disabled={pending} onClick={convertToManual}>
              Convert to manual command
            </button>
          </div>
        )}

        {convertedFromScript && !trackedScriptName && (
          <p className="service-tracking-warning" role="status">
            Script tracking disabled: converted from <code>scripts.{displayPath(convertedFromScript)}</code> to a manual command. This change will be shown in the native approval dialog.
          </p>
        )}

        <label className="service-field">
          <span>Executable</span>
          <input type="text" required placeholder="bun or /usr/bin/python3" value={executable}
            disabled={pending} onChange={(event) => updateCommand(event.target.value, args)} />
        </label>

        <fieldset className="service-args-fieldset">
          <legend>Arguments (argv)</legend>
          {args.length === 0 && <p className="muted">No arguments</p>}
          {args.map((arg, index) => (
            <div className="service-arg-row" key={index}>
              <input type="text" aria-label={`Argument ${index}`} value={arg} disabled={pending}
                onChange={(event) => {
                  const next = [...args];
                  next[index] = event.target.value;
                  updateCommand(executable, next);
                }} />
              <button type="button" className="button secondary-button" disabled={pending}
                aria-label={`Remove argument ${index}`}
                onClick={() => updateCommand(executable, args.filter((_, idx) => idx !== index))}>
                Remove
              </button>
            </div>
          ))}
          <button type="button" className="button secondary-button" disabled={pending || args.length >= 64}
            onClick={() => updateCommand(executable, [...args, ''])}>
            + Add argument
          </button>
        </fieldset>

        <label className="service-field">
          <span>Working folder (relative to project root)</span>
          <input type="text" placeholder=". or apps/web"
            value={trackedScriptName && !trackedSubdirMismatch ? '.' : relativeCwd}
            disabled={pending || (Boolean(trackedScriptName) && !trackedSubdirMismatch)}
            onChange={(event) => setRelativeCwd(event.target.value)} />
          {trackedScriptName && !trackedSubdirMismatch && (
            <span className="muted">
              Tracked package.json scripts run in the registered project root (<code>.</code>). Convert to a manual command to use a subdirectory.
            </span>
          )}
        </label>

        {trackedSubdirMismatch && (
          <div className="service-tracking-warning" role="alert">
            <p>
              Tracked <code>package.json</code> scripts cannot use subdirectory <code>{displayPath(relativeCwd)}</code> because script suggestions come from the project root.
            </p>
            <div className="service-mismatch-actions">
              <button type="button" className="button secondary-button" disabled={pending}
                onClick={() => setRelativeCwd('')}>Use project root (.)</button>
              <button type="button" className="button secondary-button" disabled={pending}
                onClick={convertToManual}>Convert to manual command</button>
            </div>
          </div>
        )}

        <label className="service-field">
          <span>Loopback health URL (optional)</span>
          <input type="url" placeholder="http://127.0.0.1:5173/health" value={healthUrl} disabled={pending}
            onChange={(event) => setHealthUrl(event.target.value)} />
        </label>

        {nameOnly && (
          <p className="muted" role="status">
            Name-only edit preserves the existing approval record without re-approval.
          </p>
        )}

        {feedback && <p className="service-form-feedback" role="status">{feedback}</p>}
        {error && <p className="service-form-error" role="alert">{error}</p>}

        <div className="service-form-actions">
          <button type="button" className="button secondary-button" disabled={pending} onClick={onCancel}>
            Cancel
          </button>
          <button type="submit" className="button primary-button"
            disabled={pending || trackedSubdirMismatch || (mode === 'create' && !selectedProjectId)}>
            {nameOnly ? 'Save service name' : 'Review & approve…'}
          </button>
        </div>
      </form>
    </InspectorPane>
  );
}

function ScopeInfo({ endpoints, owners }: { endpoints: Feed<ListenerSnapshot>; owners: Feed<ProcessSnapshot> }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const title = useId();
  const issues = [...(endpoints.latest?.issues ?? []), ...(owners.latest?.issues ?? [])];
  return (
    <>
      <button ref={trigger} type="button" className="button icon-button services-info-trigger" aria-haspopup="dialog"
        aria-label="Network scope and sampling" title="Network scope and sampling" onClick={() => dialog.current?.showModal()}>
        <Info size={15} aria-hidden="true" />Scope
      </button>
      <dialog ref={dialog} className="services-info" aria-labelledby={title} onClose={() => trigger.current?.focus()}>
        <div className="services-info-heading">
          <h2 id={title}>Network scope and sampling</h2>
          <button type="button" className="button secondary-button" onClick={() => dialog.current?.close()}>Close</button>
        </div>
        <p className="selectable">Only sockets in DevOS’s network namespace are visible here. Docker-published ports may
          appear as <code>docker-proxy</code> or may have no host listener. Separate container and Flatpak
          network namespaces are outside this list. Firewalls and routing still apply.</p>
        <dl className="socket-details tabular">
          <dt>Listeners</dt><dd><SampleTime time={endpoints.lastUsable?.sampledAt ?? endpoints.latest?.sampledAt} /></dd>
          <dt>Process attribution</dt><dd><SampleTime time={owners.latest?.sampledAt} /></dd>
        </dl>
        {endpoints.failure && <p className="selectable">Listeners · {endpoints.failure.message}</p>}
        {owners.failure && <p className="selectable">Process attribution · {owners.failure.message}</p>}
        {issues.length > 0 && <ul aria-label="Sampling issues" className="services-issue-list selectable tabular">
          {issues.map(({ source, code, affectedCount }) => (
            <li key={source + ':' + code}>{tableName[source]} · {issueText[code]} ({affectedCount})</li>
          ))}
        </ul>}
      </dialog>
    </>
  );
}

const noListeners: ListenerRow[] = [];
const noProjects: Project[] = [];

export function ServicesScreen({
  endpoints,
  owners,
  refresh,
  projects,
  registryFailed = false,
  search = '',
  onSearch,
  services,
  runs,
  logs,
  onWatchLogRun,
  projectChoices = noProjects,
  selectedFormProjectId,
  onSelectFormProject,
  formScripts,
  initialSurface,
  initialMode,
  mutationPending = false,
  mutationFeedback,
  mutationError,
  onCreateService,
  onUpdateService,
  onApproveService,
  onDeleteService,
  onStartService,
  onStopService,
  onForceStopService,
  onClearFeedback,
}: {
  endpoints: Feed<ListenerSnapshot>;
  owners: Feed<ProcessSnapshot>;
  refresh: () => Promise<void>;
  projects?: ReadonlyMap<string, string>;
  registryFailed?: boolean;
  search?: string;
  onSearch?: (value: string) => void;
  services?: ServicesFeedState;
  runs?: ServiceRunsState;
  logs?: ServiceLogsState;
  onWatchLogRun?: (target: ServiceLogWatchTarget | null) => void;
  projectChoices?: readonly Project[];
  selectedFormProjectId?: string;
  onSelectFormProject?: (projectId: string) => void;
  formScripts?: ProjectScriptsState;
  initialSurface?: ServicesSurfaceTab;
  initialMode?: ServicesInspectorMode | null;
  mutationPending?: boolean;
  mutationFeedback?: string;
  mutationError?: string;
  onCreateService?: (input: CreateServiceInput) => Promise<ServiceMutationResult>;
  onUpdateService?: (input: UpdateServiceInput) => Promise<ServiceMutationResult>;
  onApproveService?: (serviceId: string) => Promise<ServiceMutationResult>;
  onDeleteService?: (serviceId: string) => Promise<ServiceDeleteResult>;
  onStartService?: (serviceId: string) => Promise<ServiceRun>;
  onStopService?: (runId: string) => Promise<ServiceRun>;
  onForceStopService?: (runId: string) => Promise<ForceStopResult>;
  onClearFeedback?: () => void;
}) {
  const defaultSurface: ServicesSurfaceTab =
    initialSurface ?? (initialMode?.kind === 'socket' || Boolean(search.trim()) || !services ? 'ports' : 'owned');
  const [surface, setSurface] = useState<ServicesSurfaceTab>(defaultSurface);
  const [serviceFilter, setServiceFilter] = useState('');
  const [mode, setMode] = useState<ServicesInspectorMode | null>(initialMode ?? null);
  const [pausedLogByRun, setPausedLogByRun] = useState<Record<string, boolean>>({});
  const [inspectorFocusRequest, setInspectorFocusRequest] = useState<'edit' | 'inspector' | null>(null);
  const region = useRef<HTMLDivElement>(null);
  const addButton = useRef<HTMLButtonElement>(null);
  const returnFocusToAdd = useRef(false);

  const handleLogFollowChange = useCallback((runId: string, paused: boolean) => {
    setPausedLogByRun((previous) =>
      previous[runId] === paused ? previous : { ...previous, [runId]: paused },
    );
  }, []);

  const consumeInspectorFocusRequest = useCallback(() => {
    setInspectorFocusRequest(null);
  }, []);

  const ownedServices = services?.data;
  const supervisorAvailable = runs?.data?.supervisorAvailable ?? true;
  const supervisorIssue = runs?.data?.supervisorIssue ?? null;
  const runsByService = useMemo(() => groupRunsByService(runs?.data?.runs), [runs?.data?.runs]);
  const filteredServices = useMemo(() => {
    if (!ownedServices) return undefined;
    const needle = serviceFilter.trim().toLowerCase();
    if (!needle) return ownedServices;
    return ownedServices.filter((service) =>
      [
        service.name,
        service.projectName,
        formatCommandPreview(service.executable, service.args),
        service.relativeCwd,
      ].some((field) => field?.toLowerCase().includes(needle)),
    );
  }, [ownedServices, serviceFilter]);
  const serviceColumns = useMemo(
    () => buildServiceColumns({
      runsByService,
      supervisorAvailable,
      pendingServiceId: runs?.pendingServiceId,
      pendingRunId: runs?.pendingRunId,
      onStart: (serviceId) => { void onStartService?.(serviceId); },
      onStop: (runId) => { void onStopService?.(runId); },
      onForceStop: (runId) => { void onForceStopService?.(runId); },
    }),
    [onForceStopService, onStartService, onStopService, runs?.pendingRunId, runs?.pendingServiceId, runsByService, supervisorAvailable],
  );
  const query = search.trim();
  const port = Number(query);
  const valid = /^\d+$/.test(query) && port >= 1 && port <= 65_535;
  const shown = endpoints.lastUsable;
  const listeners = shown?.listeners ?? noListeners;
  const processes = owners.latest?.processes;
  const { active: attributionActive } = owners;
  const { projectPorts, myOther, system } = useMemo(() => groupPorts(
    query ? listeners.filter((row) => valid && row.localPort === port) : listeners,
    processes, projects, registryFailed, attributionActive,
  ), [listeners, query, valid, port, processes, projects, registryFailed, attributionActive]);
  const matches = projectPorts.length + myOther.length + system.length;

  const activeMode: ServicesInspectorMode | null = mode;

  const selectedService = activeMode?.kind === 'service' || activeMode?.kind === 'edit'
    ? ownedServices?.find((item) => item.id === activeMode.serviceId)
    : undefined;
  const selectedSocket = activeMode?.kind === 'socket'
    ? (projectPorts.find(({ row }) => row.id === activeMode.socketId)
      ?? myOther.find(({ row }) => row.id === activeMode.socketId)
      ?? system.find(({ row }) => row.id === activeMode.socketId))
    : undefined;

  const selectedServiceId = activeMode?.kind === 'service' ? selectedService?.id ?? '' : '';
  const selectedSocketId = activeMode?.kind === 'socket' ? selectedSocket?.row.id ?? '' : '';

  const handleSelectSurface = useCallback((next: ServicesSurfaceTab) => {
    setSurface(next);
    setMode((previous) => {
      if (!previous) return null;
      if (next === 'owned' && previous.kind === 'socket') return null;
      if (next === 'ports' && previous.kind !== 'socket') return null;
      return previous;
    });
  }, []);

  const chooseService = useCallback((id: string) => {
    returnFocusToAdd.current = false;
    onClearFeedback?.();
    setSurface('owned');
    setMode((previous) => {
      const keepTab = previous?.kind === 'service' ? previous.tab : undefined;
      return { kind: 'service', serviceId: id, tab: keepTab };
    });
  }, [onClearFeedback]);

  const selectedServiceRuns = selectedService ? runsByService.get(selectedService.id) : undefined;
  const activeInspectorTab: ServiceInspectorTab =
    activeMode?.kind === 'service' ? (activeMode.tab ?? 'details') : 'details';
  const pinnedInspectorLogRunId: string | null =
    activeMode?.kind === 'service' ? (activeMode.logRunId ?? null) : null;
  const watchedLogRun = useMemo(() => {
    if (activeMode?.kind !== 'service' || activeInspectorTab !== 'logs' || !selectedService) {
      return undefined;
    }
    const entries = selectedServiceRuns ?? [];
    if (entries.length === 0) return undefined;
    const pinned = pinnedInspectorLogRunId
      ? entries.find((run) => run.runId === pinnedInspectorLogRunId)
      : undefined;
    return pinned ?? entries[0];
  }, [activeInspectorTab, activeMode?.kind, pinnedInspectorLogRunId, selectedService, selectedServiceRuns]);

  const watchedLogRunId = watchedLogRun?.runId ?? null;
  const watchedLogRunActive = Boolean(watchedLogRun && isActiveRunState(watchedLogRun.state));
  const watchedLogRunPaused = watchedLogRunId ? Boolean(pausedLogByRun[watchedLogRunId]) : false;

  useEffect(() => {
    if (!onWatchLogRun) return;
    if (watchedLogRunId) {
      onWatchLogRun(
        watchedLogRunPaused
          ? { runId: watchedLogRunId, active: watchedLogRunActive, paused: true }
          : { runId: watchedLogRunId, active: watchedLogRunActive },
      );
    } else {
      onWatchLogRun(null);
    }
  }, [onWatchLogRun, watchedLogRunActive, watchedLogRunId, watchedLogRunPaused]);

  useEffect(() => () => {
    onWatchLogRun?.(null);
  }, [onWatchLogRun]);

  const chooseSocket = useCallback((id: string) => {
    returnFocusToAdd.current = false;
    onClearFeedback?.();
    setSurface('ports');
    setMode({ kind: 'socket', socketId: id });
  }, [onClearFeedback]);

  const openCreateForm = useCallback(() => {
    returnFocusToAdd.current = true;
    onClearFeedback?.();
    const defaultProjectId = selectedFormProjectId || projectChoices[0]?.id || '';
    if (defaultProjectId && !selectedFormProjectId) onSelectFormProject?.(defaultProjectId);
    setSurface('owned');
    setMode({ kind: 'create', projectId: defaultProjectId });
  }, [onClearFeedback, onSelectFormProject, projectChoices, selectedFormProjectId]);

  const active = endpoints.active;
  const listener = listenerStatus(endpoints);
  const attribution = processStatus(owners);
  const coverageComplete = Boolean(shown?.tables.every(({ status }) => status === 'complete'));
  const complete = coverageComplete && endpoints.latest?.sampledAt === shown?.sampledAt &&
    !endpoints.failure && !endpoints.awaitingFresh && active;
  const listenerCount = coverageComplete
    ? (listeners.length === 1 ? '1 listening socket' : listeners.length + ' listening sockets')
    : listeners.length + (listeners.length === 1 ? ' observed socket' : ' observed sockets');
  const matchCount = matches === 1 ? '1 matching socket' : matches + ' matching sockets';
  const listenerBadge = query ? (valid && (matches > 0 || complete) ? matchCount : undefined)
    : shown ? listenerCount : undefined;
  const activeRunCount = useMemo(() => {
    if (!ownedServices?.length) return 0;
    let count = 0;
    for (const service of ownedServices) {
      const latestRun = runsByService.get(service.id)?.[0];
      if (latestRun && isActiveRunState(latestRun.state)) count += 1;
    }
    return count;
  }, [ownedServices, runsByService]);
  const toolbarBadge = services && activeRunCount > 0 ? `${activeRunCount} active` : undefined;
  const serviceTabs = useMemo(
    () => [
      { id: 'owned' as const, label: 'Owned services', count: ownedServices?.length },
      { id: 'ports' as const, label: 'Listening ports', count: shown ? listeners.length : undefined },
    ],
    [listeners.length, ownedServices?.length, shown],
  );

  const warning = listener.warning ?? attribution.warning;
  const invalidPort = Boolean(query && !valid);
  const searchFeedback = invalidPort ? 'Enter a port from 1 to 65535.' : listenerBadge ?? 'No verified matches to display';
  const notice = warning ?? (invalidPort ? searchFeedback : undefined);

  function closeInspector() {
    if (activeMode?.kind === 'edit' && selectedService) {
      setInspectorFocusRequest('edit');
      setMode({ kind: 'service', serviceId: selectedService.id });
      return;
    }
    setMode(null);
    if (returnFocusToAdd.current) {
      returnFocusToAdd.current = false;
      addButton.current?.focus();
      return;
    }
    if (!region.current) return;
    const buttons = visibleTableRowButtons(region.current);
    (buttons.find((button) => button.getAttribute('aria-current') === 'true') ?? buttons[0] ?? region.current).focus();
  }

  const resolvedCreateProjectId = selectedFormProjectId || (activeMode?.kind === 'create' ? activeMode.projectId : undefined) || projectChoices[0]?.id || '';

  const inspectorNode = activeMode?.kind === 'create' ? (
    <ServiceFormInspector
      key={'create:' + resolvedCreateProjectId}
      mode="create"
      projects={projectChoices}
      scripts={formScripts}
      selectedProjectId={resolvedCreateProjectId}
      onSelectProject={(projectId) => onSelectFormProject?.(projectId)}
      pending={mutationPending}
      feedback={mutationFeedback}
      error={mutationError}
      onSubmitCreate={(input) => {
        void onCreateService?.(input).then((result) => {
          if (result.outcome === 'saved') {
            returnFocusToAdd.current = false;
            setInspectorFocusRequest('inspector');
            setMode({ kind: 'service', serviceId: result.definition.id });
          }
        });
      }}
      onCancel={closeInspector}
    />
  ) : activeMode?.kind === 'edit' && selectedService ? (
    <ServiceFormInspector
      key={'edit:' + selectedService.id}
      mode="edit"
      existing={selectedService}
      projects={projectChoices}
      selectedProjectId={selectedService.projectId}
      onSelectProject={() => {}}
      pending={mutationPending}
      feedback={mutationFeedback}
      error={mutationError}
      onSubmitUpdate={(input) => {
        void onUpdateService?.(input).then((result) => {
          if (result.outcome === 'saved') {
            setInspectorFocusRequest('inspector');
            setMode({ kind: 'service', serviceId: result.definition.id });
          }
        });
      }}
      onCancel={closeInspector}
    />
  ) : activeMode?.kind === 'service' && selectedService ? (
    <ServiceInspector
      service={selectedService}
      serviceRuns={selectedServiceRuns}
      supervisorAvailable={supervisorAvailable}
      supervisorIssue={supervisorIssue}
      activeTab={activeInspectorTab}
      pinnedLogRunId={pinnedInspectorLogRunId}
      initialStreamFilter={activeMode.streamFilter}
      initialClearedThrough={activeMode.clearedThrough}
      logs={logs}
      pending={mutationPending}
      lifecycleBusy={Boolean(
        runs?.pendingServiceId === selectedService.id ||
        (runs?.pendingRunId && selectedServiceRuns?.[0]?.runId === runs.pendingRunId),
      )}
      feedback={mutationFeedback}
      error={mutationError}
      focusRequest={inspectorFocusRequest}
      onConsumeFocusRequest={consumeInspectorFocusRequest}
      onLogFollowChange={handleLogFollowChange}
      onSelectTab={(tab, nextLogRunId) => {
        setMode({
          kind: 'service',
          serviceId: selectedService.id,
          tab,
          logRunId: nextLogRunId !== undefined ? (nextLogRunId ?? undefined) : activeMode.logRunId,
        });
      }}
      onSelectLogRun={(nextLogRunId) => {
        setMode({
          kind: 'service',
          serviceId: selectedService.id,
          tab: 'logs',
          logRunId: nextLogRunId ?? undefined,
        });
      }}
      onStart={(serviceId) => { void onStartService?.(serviceId); }}
      onStop={(runId) => { void onStopService?.(runId); }}
      onForceStop={(runId) => { void onForceStopService?.(runId); }}
      onApprove={(serviceId) => { void onApproveService?.(serviceId); }}
      onEdit={(service) => {
        onClearFeedback?.();
        setMode({ kind: 'edit', serviceId: service.id });
      }}
      onDelete={(serviceId) => {
        void onDeleteService?.(serviceId).then((result) => {
          if (result.outcome === 'deleted') {
            setMode(null);
          }
        });
      }}
      onClose={closeInspector}
    />
  ) : activeMode?.kind === 'socket' && selectedSocket ? (
    <SocketInspector entry={selectedSocket} owners={owners} onClose={closeInspector} />
  ) : null;

  return (
    <section
      className="services-workbench"
      aria-label="Services and listening ports"
      onKeyDown={(event) => {
        if (
          inspectorNode &&
          event.key === 'Escape' &&
          !event.defaultPrevented &&
          (typeof document === 'undefined' || !document.querySelector('dialog[open]'))
        ) {
          event.preventDefault();
          closeInspector();
        }
      }}
    >
      <ToolbarSlot title="Services" badge={toolbarBadge}>
        <button ref={addButton} type="button" className="button primary-button" onClick={openCreateForm}>
          <Plus size={15} aria-hidden="true" /> Add service
        </button>
        <RefreshButton label="Refresh services" aria-disabled={!active && !services} onRefresh={refresh} />
      </ToolbarSlot>

      {services && (
        <ViewTabs
          label="Services views"
          tabs={serviceTabs}
          activeTab={surface}
          onSelect={handleSelectSurface}
        />
      )}

      {surface === 'owned' ? (
        <>
          <FilterBar
            search={{
              id: 'service-search',
              label: 'Filter owned services',
              placeholder: 'Filter by service, project, or command…',
              value: serviceFilter,
              onValueChange: setServiceFilter,
            }}
            status={
              serviceFilter.trim() && ownedServices && filteredServices ? (
                <span className="filter-bar-count muted tabular">
                  {filteredServices.length === 1 ? '1 matching service' : `${filteredServices.length} matching services`}
                </span>
              ) : undefined
            }
          />
          <div className="services-panes">
            <SplitPane inspector={inspectorNode}>
              <div
                className="services-owned-pane"
                role="region"
                aria-label="Owned services"
                tabIndex={0}
                ref={region}
                onKeyDown={navigateTableRows}
              >
                {!supervisorAvailable && (
                  <div className="service-supervisor-banner">
                    <CapabilityBanner title={supervisorIssue ?? 'Service supervisor is unavailable.'} tone="warning" />
                  </div>
                )}
                {runs?.error && (
                  <p className="services-empty service-form-error" role="alert">{runs.error}</p>
                )}
                {!(activeMode?.kind === 'service' && selectedService) && !(activeMode?.kind === 'create' || (activeMode?.kind === 'edit' && selectedService)) && (
                  <>
                    {mutationFeedback && <p className="services-empty service-form-feedback" role="status">{mutationFeedback}</p>}
                    {mutationError && <p className="services-empty service-form-error" role="alert">{mutationError}</p>}
                  </>
                )}
                {services?.isPending && !ownedServices ? (
                  <p className="services-empty muted" role="status">Loading service definitions…</p>
                ) : services?.error && !ownedServices ? (
                  <div className="services-empty">
                    <p className="service-form-error" role="alert">{services.error}</p>
                    {services.onRetry && (
                      <button type="button" className="button secondary-button" onClick={services.onRetry}>Try again</button>
                    )}
                  </div>
                ) : ownedServices && ownedServices.length > 0 ? (
                  filteredServices && filteredServices.length > 0 ? (
                    <DataTable
                      label="Owned services"
                      columns={serviceColumns}
                      rows={filteredServices}
                      getRowId={(service) => service.id}
                      selection={{ id: selectedServiceId, onSelect: chooseService }}
                    />
                  ) : (
                    <p className="services-empty muted" role="status">No matching services</p>
                  )
                ) : (
                  <p className="services-empty muted">No service definitions yet. Click Add service to define a project command.</p>
                )}
              </div>
            </SplitPane>
          </div>
        </>
      ) : (
        <>
          <FilterBar
            search={{
              id: 'port-search',
              label: 'Find a port',
              inputMode: 'numeric',
              placeholder: 'Port 3000…',
              'aria-invalid': invalidPort || undefined,
              'aria-describedby': query ? 'port-search-status' : undefined,
              value: search,
              onValueChange: (value) => onSearch?.(value),
            }}
            status={
              <>
                <span id="port-search-status" className="sr-only" role="status">{query && searchFeedback}</span>
                {listenerBadge && (!query || valid) && (
                  <span className="filter-bar-count muted tabular">{listenerBadge}</span>
                )}
              </>
            }
            trailing={
              <div className="services-feeds">
                <StatusIndicator label={listener.label} tone={listener.tone} />
                <StatusIndicator label={attribution.label} tone={attribution.tone} />
                <ScopeInfo endpoints={endpoints} owners={owners} />
              </div>
            }
          />

          {notice && (
            <CapabilityBanner
              title={notice}
              detail={warning && shown?.sampledAt ? `Last verified sample: ${shown.sampledAt.slice(0, 19).replace('T', ' ')} UTC` : undefined}
              tone={warning ? (listener.warning ? listener.tone : attribution.tone) : 'warning'}
            />
          )}

          <div className="services-panes">
            <SplitPane inspector={inspectorNode}>
              <div
                className="services-groups services-listeners"
                role="region"
                aria-label="Listening socket groups"
                tabIndex={0}
                ref={region}
                onKeyDown={navigateTableRows}
              >
                {query && matches === 0 ? (
                  <p className="services-empty muted">{valid && complete ? 'No listening sockets on that port' : 'No verified matches to display'}</p>
                ) : (
                  <>
                    <SocketGroup key={'projects:' + query} label="Project dev servers" rows={projectPorts} open
                      selectedId={selectedSocketId} onSelect={chooseSocket}
                      empty={complete && !listeners.length ? 'No listening ports in the last sample'
                        : owners.latest ? 'No listening ports matched to registered projects' : 'Waiting for process attribution'} />
                    <SocketGroup key={'other:' + query} label="My other ports" rows={myOther} open={Boolean(query && myOther.length)}
                      selectedId={selectedSocketId} onSelect={chooseSocket} empty="No other matching ports" />
                    <SocketGroup key={'system:' + query} label="System / other users" rows={system} open={Boolean(query && system.length)}
                      selectedId={selectedSocketId} onSelect={chooseSocket} empty="No matching system or other-user ports" />
                  </>
                )}
              </div>
            </SplitPane>
          </div>
        </>
      )}
    </section>
  );
}

export function ServicesPage() {
  const [search, setSearch] = useState('');
  const [selectedProjectId, setSelectedProjectId] = useState('');
  const [feedback, setFeedback] = useState<string>();
  const [errorMessage, setErrorMessage] = useState<string>();
  const [watchedLogRunId, setWatchedLogRunId] = useState<string | null>(null);

  const client = useQueryClient();
  const monitor = useListenerMonitor();
  const [runsMonitor] = useState(() => new ServiceRunsMonitor(client));
  const [logsMonitor] = useState(() => new ServiceRunLogsMonitor(client));
  useEffect(() => observeWindowAttention(runsMonitor.setAttention), [runsMonitor]);
  useEffect(() => observeWindowAttention(logsMonitor.setAttention), [logsMonitor]);

  const handleWatchLogRun = useCallback((target: ServiceLogWatchTarget | null) => {
    setWatchedLogRunId(target?.runId ?? null);
    logsMonitor.setTarget(target);
  }, [logsMonitor]);

  const registry = useQuery(workspaceProjects);
  const serviceDefs = useQuery(serviceDefinitionsQuery);
  const runsQuery = useQuery<ServiceRunList>({
    queryKey: serviceRunsQuery.queryKey,
    queryFn: skipToken,
    gcTime: Infinity,
  });
  const runsStatus = useQuery<ServiceRunsStatus>({
    queryKey: serviceRunsStatusKey,
    queryFn: skipToken,
    initialData: emptyServiceRunsStatus,
    gcTime: Infinity,
  });
  const watchedLogsQuery = useQuery<ServiceRunLogs>({
    queryKey: watchedLogRunId ? serviceRunLogsKey(watchedLogRunId) : ['services', 'logs', '__none'],
    queryFn: skipToken,
    gcTime: Infinity,
  });
  const logsStatus = useQuery<ServiceRunLogsStatus>({
    queryKey: serviceRunLogsStatusKey,
    queryFn: skipToken,
    initialData: emptyServiceRunLogsStatus,
    gcTime: Infinity,
  });

  const availableProjects = useMemo(
    () => (registry.data?.projects ?? []).filter((project) => project.rootState === 'available'),
    [registry.data],
  );
  const activeProjectId = availableProjects.some((p) => p.id === selectedProjectId)
    ? selectedProjectId
    : (availableProjects[0]?.id ?? '');

  const scriptsQuery = useQuery({
    ...projectScriptsQuery(activeProjectId),
    enabled: Boolean(activeProjectId),
  });

  const projectsMap = useMemo(
    () => registry.data && new Map(availableProjects.map(({ id, name }) => [id, name])),
    [availableProjects, registry.data],
  );

  function handleMutationOutcome(result: ServiceMutationResult) {
    const next = formatServiceMutationFeedback(result);
    setFeedback(next.feedback);
    setErrorMessage(next.error);
  }

  const createMutation = useMutation<ServiceMutationResult, IpcError, CreateServiceInput>({
    networkMode: 'always',
    retry: false,
    mutationFn: createServiceDefinition,
    onMutate: () => {
      setFeedback(undefined);
      setErrorMessage(undefined);
    },
    onSuccess: async (result) => {
      handleMutationOutcome(result);
      if (result.outcome === 'saved') {
        upsertServiceDefinition(client, result.definition);
        await client.invalidateQueries({ queryKey: serviceDefinitionsQuery.queryKey });
      }
    },
    onError: (err) => setErrorMessage(err.message),
  });

  const updateMutation = useMutation<ServiceMutationResult, IpcError, UpdateServiceInput>({
    networkMode: 'always',
    retry: false,
    mutationFn: updateServiceDefinition,
    onMutate: () => {
      setFeedback(undefined);
      setErrorMessage(undefined);
    },
    onSuccess: async (result) => {
      handleMutationOutcome(result);
      if (result.outcome === 'saved') {
        upsertServiceDefinition(client, result.definition);
        await client.invalidateQueries({ queryKey: serviceDefinitionsQuery.queryKey });
      }
    },
    onError: (err) => setErrorMessage(err.message),
  });

  const approveMutation = useMutation<ServiceMutationResult, IpcError, string>({
    networkMode: 'always',
    retry: false,
    mutationFn: approveServiceDefinition,
    onMutate: () => {
      setFeedback(undefined);
      setErrorMessage(undefined);
    },
    onSuccess: async (result) => {
      handleMutationOutcome(result);
      if (result.outcome === 'saved') {
        upsertServiceDefinition(client, result.definition);
        await client.invalidateQueries({ queryKey: serviceDefinitionsQuery.queryKey });
      }
    },
    onError: (err) => setErrorMessage(err.message),
  });

  const deleteMutation = useMutation<ServiceDeleteResult, IpcError, string>({
    networkMode: 'always',
    retry: false,
    mutationFn: deleteServiceDefinition,
    onMutate: () => {
      setFeedback(undefined);
      setErrorMessage(undefined);
    },
    onSuccess: async (result, deletedServiceId) => {
      if (result.outcome === 'cancelled') {
        setFeedback('Deletion cancelled.');
        return;
      }
      const knownRunIds = (runsQuery.data?.runs ?? [])
        .filter((entry) => entry.serviceId === deletedServiceId)
        .map((entry) => entry.runId);
      purgeServiceLogsForService(client, deletedServiceId, knownRunIds);
      setFeedback('Service definition deleted.');
      await client.invalidateQueries({ queryKey: serviceDefinitionsQuery.queryKey });
      await runsMonitor.refresh();
    },
    onError: (err) => setErrorMessage(err.message),
  });

  const startMutation = useMutation(
    startServiceMutationOptions(client, runsMonitor, {
      onMutate: () => {
        setFeedback(undefined);
        setErrorMessage(undefined);
      },
      onSuccess: (run) => {
        setFeedback(run.state === 'running' ? 'Service started.' : 'Service start requested.');
      },
      onError: (err) => {
        setErrorMessage(err.message);
      },
    }),
  );

  const stopMutation = useMutation<ServiceRun, IpcError, string>({
    networkMode: 'always',
    retry: false,
    mutationFn: stopService,
    onMutate: () => {
      setFeedback(undefined);
      setErrorMessage(undefined);
    },
    onSuccess: (run) => {
      upsertServiceRun(client, run);
      if (run.state === 'stopping' && run.forceStopAvailable) {
        setFeedback('Graceful stop timed out after 5 seconds. Force stop is available.');
      } else if (run.state === 'stopping' && run.outcomeReason === 'exited_pending_reconciliation') {
        setFeedback('The service had already exited; finalizing exit status.');
      } else if (run.state === 'stopping') {
        setFeedback('Stop requested.');
      } else if (run.outcomeReason === 'stopped') {
        setFeedback('Service stopped.');
      } else {
        setFeedback('The service had already exited.');
      }
    },
    onError: (err) => {
      setErrorMessage(err.message);
      void refreshServiceRuns(client, runsMonitor);
    },
  });

  const forceStopMutation = useMutation<ForceStopResult, IpcError, string>({
    networkMode: 'always',
    retry: false,
    mutationFn: forceStopService,
    onMutate: () => {
      setFeedback(undefined);
      setErrorMessage(undefined);
    },
    onSuccess: (result) => {
      if (result.outcome !== 'cancelled') {
        upsertServiceRun(client, result.run);
      }
      setFeedback(formatForceStopFeedback(result));
    },
    onError: (err) => {
      setErrorMessage(err.message);
      void refreshServiceRuns(client, runsMonitor);
    },
  });

  const refreshAll = useCallback(async () => {
    await Promise.all([
      monitor.refresh(),
      runsMonitor.refresh(),
      logsMonitor.manualRefresh(),
      serviceDefs.refetch(),
      registry.refetch(),
    ]);
  }, [logsMonitor, monitor, registry, runsMonitor, serviceDefs]);

  const snapshotsByRunId = useMemo(
    () => (watchedLogRunId ? { [watchedLogRunId]: watchedLogsQuery.data } : undefined),
    [watchedLogRunId, watchedLogsQuery.data],
  );

  const mutationPending =
    createMutation.isPending ||
    updateMutation.isPending ||
    approveMutation.isPending ||
    deleteMutation.isPending;

  return (
    <ServicesScreen
      endpoints={monitor.endpoints}
      owners={monitor.owners}
      refresh={refreshAll}
      projects={projectsMap}
      registryFailed={registry.isError}
      search={search}
      onSearch={setSearch}
      services={{
        data: serviceDefs.data?.services,
        isPending: serviceDefs.isPending,
        error: serviceDefs.error?.message,
        onRetry: () => { void serviceDefs.refetch(); },
      }}
      runs={{
        data: runsQuery.data,
        error: runsStatus.data?.failure?.message,
        pendingServiceId: startMutation.isPending ? startMutation.variables : undefined,
        pendingRunId: stopMutation.isPending
          ? stopMutation.variables
          : forceStopMutation.isPending
            ? forceStopMutation.variables
            : undefined,
      }}
      logs={{
        snapshotsByRunId,
        loadingEarlier: Boolean(logsStatus.data?.loadingEarlier),
        error:
          logsStatus.data?.runId === watchedLogRunId
            ? logsStatus.data?.failure?.message
            : undefined,
        onRetry: () => { void logsMonitor.manualRefresh(); },
        onLoadEarlier: () => logsMonitor.loadEarlier(),
      }}
      onWatchLogRun={handleWatchLogRun}
      projectChoices={availableProjects}
      selectedFormProjectId={activeProjectId}
      onSelectFormProject={setSelectedProjectId}
      formScripts={{
        data: scriptsQuery.data,
        isPending: scriptsQuery.isPending,
        error: scriptsQuery.error?.message,
      }}
      mutationPending={mutationPending}
      mutationFeedback={feedback}
      mutationError={errorMessage}
      onCreateService={(input) => createMutation.mutateAsync(input)}
      onUpdateService={(input) => updateMutation.mutateAsync(input)}
      onApproveService={(id) => approveMutation.mutateAsync(id)}
      onDeleteService={(id) => deleteMutation.mutateAsync(id)}
      onStartService={(id) => startMutation.mutateAsync(id)}
      onStopService={(runId) => stopMutation.mutateAsync(runId)}
      onForceStopService={(runId) => forceStopMutation.mutateAsync(runId)}
      onClearFeedback={() => {
        setFeedback(undefined);
        setErrorMessage(undefined);
      }}
    />
  );
}
