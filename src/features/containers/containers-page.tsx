import { useCallback, useId, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { Link } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Box, FolderGit2, HardDrive, Layers, Network, Play, RotateCw, Square } from 'lucide-react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { CapabilityBanner } from '../../components/ui/capability-banner';
import {
  DataTable,
  navigateTableRows,
  visibleTableRowButtons,
  type DataColumn,
} from '../../components/ui/data-table';
import { EmptyState } from '../../components/ui/empty-state';
import { ErrorState } from '../../components/ui/error-state';
import { FilterBar } from '../../components/ui/filter-bar';
import { LogViewer, type LogStreamFilter, type LogViewerState } from '../../components/ui/log-viewer';
import { RefreshButton } from '../../components/ui/refresh-button';
import { InspectorPane, SplitPane } from '../../components/ui/split-pane';
import { StatusIndicator } from '../../components/ui/status-indicator';
import {
  containerAction,
  type AdapterStatus,
  type ContainerAction,
  type ContainerActionResult,
  type ContainerDetail,
  type ContainerHealthStatus,
  type ContainerInventorySnapshot,
  type ContainerLogs,
  type ContainerPortBinding,
  type ContainerState,
  type ContainerSummary,
  type ImageSummary,
  type NetworkSummary,
  type VolumeSummary,
} from '../../ipc/containers';
import type { Project } from '../../ipc/workspace';
import { useSettingsStorage } from '../settings/settings-storage';
import { formatBytes } from '../system/system-display';
import { workspaceProjects } from '../workspace/workspace-data';
import {
  containerLogsKey,
  DEFAULT_RENDERED_LOG_LINES,
  EARLIER_LOG_FETCH_LIMIT,
  formatContainerLogUnavailableMessage,
  MAX_CLIENT_LOG_ENTRIES,
  sliceRenderedLogWindow,
} from './container-logs';
import type { ContainerFeed } from './container-monitor';
import {
  containerDetailQueryKey,
  useContainerDetail,
  useContainerLogs,
  useContainerMonitor,
} from './container-provider';

export type ContainerInventoryTab = 'containers' | 'images' | 'networks' | 'volumes';
export type ContainerInspectorTab = 'details' | 'logs';

type ContainerGroup = {
  key: string;
  title: string;
  projectId: string | null;
  projectName?: string;
  rows: ContainerSummary[];
};

const stateTone: Record<ContainerState, 'success' | 'warning' | 'danger' | 'neutral'> = {
  running: 'success',
  paused: 'warning',
  restarting: 'warning',
  exited: 'neutral',
  created: 'neutral',
  dead: 'danger',
  removing: 'warning',
  unknown: 'neutral',
};

const stateLabel: Record<ContainerState, string> = {
  running: 'Running',
  paused: 'Paused',
  restarting: 'Restarting',
  exited: 'Exited',
  created: 'Created',
  dead: 'Dead',
  removing: 'Removing',
  unknown: 'Unknown',
};

const healthTone: Record<ContainerHealthStatus, 'success' | 'warning' | 'danger' | 'neutral'> = {
  healthy: 'success',
  unhealthy: 'danger',
  starting: 'warning',
  none: 'neutral',
};

const healthLabel: Record<ContainerHealthStatus, string> = {
  healthy: 'Healthy',
  unhealthy: 'Unhealthy',
  starting: 'Health starting',
  none: '',
};

const tabLabels: { id: ContainerInventoryTab; label: string }[] = [
  { id: 'containers', label: 'Containers' },
  { id: 'images', label: 'Images' },
  { id: 'networks', label: 'Networks' },
  { id: 'volumes', label: 'Volumes' },
];

function SampleTime({ time }: { time?: string | null }) {
  return time ? (
    <time dateTime={time}>{time.slice(0, 19).replace('T', ' ')} UTC</time>
  ) : (
    <span>No sample yet</span>
  );
}

export function formatPortSummary(ports: readonly ContainerPortBinding[]): string {
  if (ports.length === 0) return 'None';
  const formatted = ports.slice(0, 3).map((port) => {
    if (port.hostPort != null) {
      const host = port.hostIp && port.hostIp !== '0.0.0.0' ? port.hostIp : '*';
      return `${host}:${port.hostPort}→${port.containerPort}/${port.protocol}`;
    }
    return `${port.containerPort}/${port.protocol}`;
  });
  return ports.length > 3 ? `${formatted.join(', ')} +${ports.length - 3}` : formatted.join(', ');
}

function groupContainers(
  containers: readonly ContainerSummary[],
  projectsById: ReadonlyMap<string, Project>,
): ContainerGroup[] {
  const composeGroups = new Map<string, ContainerGroup>();
  const standalone: ContainerSummary[] = [];

  for (const container of containers) {
    if (container.compose) {
      const key = container.compose.project;
      const existing = composeGroups.get(key);
      const linkedProject = container.compose.projectId
        ? projectsById.get(container.compose.projectId)
        : undefined;
      if (existing) {
        existing.rows.push(container);
        if (!existing.projectId && container.compose.projectId) {
          existing.projectId = container.compose.projectId;
          existing.projectName = linkedProject?.name;
        }
      } else {
        composeGroups.set(key, {
          key: `compose:${key}`,
          title: `Compose · ${key}`,
          projectId: container.compose.projectId,
          projectName: linkedProject?.name,
          rows: [container],
        });
      }
    } else {
      standalone.push(container);
    }
  }

  const ordered = [...composeGroups.values()].sort((a, b) => a.title.localeCompare(b.title));
  if (standalone.length > 0) {
    ordered.push({
      key: 'standalone',
      title: 'Standalone containers',
      projectId: null,
      rows: standalone,
    });
  }
  return ordered;
}

function adapterBannerInfo(
  snapshot: ContainerInventorySnapshot,
): { title: string; detail: string; tone: 'warning' | 'danger' | 'neutral' } | null {
  const engineIssue = snapshot.issues.find((issue) => issue.source === 'engine');
  switch (snapshot.adapterStatus) {
    case 'socketMissing':
      return {
        title: 'Docker socket not found',
        detail:
          engineIssue?.message ??
          'DevOS checked /run/docker.sock and $XDG_RUNTIME_DIR/docker.sock. Start Docker Engine or install Docker locally to inspect containers.',
        tone: 'neutral',
      };
    case 'permissionDenied':
      return {
        title: 'Docker socket permission denied',
        detail:
          'DevOS does not have permission to connect to the local Docker socket. DevOS uses your existing session permissions and never elevates privileges.',
        tone: 'danger',
      };
    case 'daemonUnavailable':
      return {
        title: 'Docker daemon unavailable',
        detail:
          engineIssue?.message ??
          'The Docker Engine daemon did not respond on the local Unix socket.',
        tone: 'warning',
      };
    case 'unsupportedApi':
      return {
        title: 'Unsupported container runtime',
        detail:
          engineIssue?.message ??
          'This endpoint is not a compatible Docker Engine API (1.41+).',
        tone: 'warning',
      };
    default:
      return null;
  }
}

function feedStatusSummary(
  dockerEnabled: boolean,
  feed: ContainerFeed,
): {
  label: string;
  tone: 'success' | 'warning' | 'danger' | 'neutral';
  warning?: string;
} {
  if (!dockerEnabled) {
    return { label: 'Disabled', tone: 'neutral' };
  }
  if (feed.failure) {
    return {
      label: feed.lastUsable ? 'Containers stale' : 'Containers unavailable',
      tone: 'danger',
      warning: feed.lastUsable ? `Stale · ${feed.failure.message}` : feed.failure.message,
    };
  }
  const latest = feed.latest;
  if (!latest) {
    return { label: 'Checking Docker…', tone: 'neutral' };
  }
  if (latest.adapterStatus !== 'available') {
    const stalePrefix = feed.lastUsable ? 'Stale · ' : '';
    const map: Record<Exclude<AdapterStatus, 'available'>, { label: string; tone: 'warning' | 'danger' | 'neutral' }> = {
      disabled: { label: 'Disabled', tone: 'neutral' },
      socketMissing: { label: 'Socket missing', tone: 'neutral' },
      permissionDenied: { label: 'Permission denied', tone: 'danger' },
      daemonUnavailable: { label: 'Daemon unavailable', tone: 'warning' },
      unsupportedApi: { label: 'Unsupported runtime', tone: 'warning' },
    };
    const meta = map[latest.adapterStatus];
    return {
      label: feed.lastUsable ? `Stale · ${meta.label}` : meta.label,
      tone: meta.tone,
      warning: latest.issues[0]?.message ? `${stalePrefix}${latest.issues[0].message}` : undefined,
    };
  }
  if (latest.issues.length > 0) {
    return {
      label: 'Inventory partial',
      tone: 'warning',
      warning: latest.issues.map((issue) => issue.message).join(' '),
    };
  }
  const scopeLabel =
    latest.socketScope === 'rootless'
      ? 'Rootless socket'
      : latest.socketScope === 'namedPipe'
        ? 'Named pipe'
        : 'System socket';
  const versionLabel = latest.engineVersion ? `Docker ${latest.engineVersion}` : 'Docker Engine';
  return {
    label: `${versionLabel} · ${scopeLabel}`,
    tone: 'success',
  };
}

export type PendingContainerAction = {
  containerId: string;
  action: ContainerAction;
};

export type ContainerActionNotice = {
  containerId: string;
  tone: 'info' | 'error';
  message: string;
};

export function formatContainerActionFeedback(
  action: ContainerAction,
  result: ContainerActionResult,
): string {
  if (result.outcome === 'cancelled') {
    return 'Container action cancelled.';
  }
  if (result.outcome === 'alreadyInState') {
    return `Container is already ${result.detail.state}.`;
  }
  switch (action) {
    case 'start':
      return 'Container started.';
    case 'stop':
      return 'Container stopped.';
    case 'restart':
      return 'Container restarted.';
  }
}

function pendingActionLabel(action: ContainerAction): string {
  switch (action) {
    case 'start':
      return 'Starting…';
    case 'stop':
      return 'Stopping…';
    case 'restart':
      return 'Restarting…';
  }
}

export function ContainersPage() {
  const queryClient = useQueryClient();
  const { ready, settings, save } = useSettingsStorage();
  const { inventory, refresh, refreshLogs } = useContainerMonitor();
  const projectsQuery = useQuery({ ...workspaceProjects, enabled: ready });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [inspectorClosed, setInspectorClosed] = useState(false);
  const [inspectorTab, setInspectorTab] = useState<ContainerInspectorTab>('details');
  const [logsPaused, setLogsPaused] = useState(false);
  const [pendingAction, setPendingAction] = useState<PendingContainerAction | null>(null);
  const [actionNotice, setActionNotice] = useState<ContainerActionNotice | null>(null);

  const dockerEnabled = Boolean(settings.data?.dockerEnabled);
  const shown = inventory.lastUsable ?? inventory.latest;
  const activeContainerId = useMemo(() => {
    if (!dockerEnabled || inspectorClosed || !shown || shown.containers.length === 0) {
      return null;
    }
    if (selectedId && shown.containers.some((c) => c.id === selectedId)) {
      return selectedId;
    }
    return shown.containers[0].id;
  }, [dockerEnabled, inspectorClosed, selectedId, shown]);

  const detailQuery = useContainerDetail(activeContainerId, dockerEnabled && Boolean(activeContainerId));
  const logsTargetId =
    dockerEnabled && inspectorTab === 'logs' && !inspectorClosed ? activeContainerId : null;
  const logsState = useContainerLogs(logsTargetId, Boolean(logsTargetId), logsPaused);

  const actionMutation = useMutation({
    mutationFn: ({ containerId, action }: PendingContainerAction) =>
      containerAction(containerId, action),
    onMutate: (variables) => {
      setPendingAction(variables);
      setActionNotice(null);
    },
    onSuccess: (result, variables) => {
      if (result.outcome !== 'cancelled') {
        queryClient.setQueryData(containerDetailQueryKey(variables.containerId), result.detail);
        if (variables.action !== 'stop') {
          queryClient.removeQueries({
            queryKey: containerLogsKey(variables.containerId),
            exact: true,
          });
          if (inspectorTab === 'logs' && activeContainerId === variables.containerId) {
            void refreshLogs();
          }
        }
        void refresh();
      }
      setActionNotice({
        containerId: variables.containerId,
        tone: 'info',
        message: formatContainerActionFeedback(variables.action, result),
      });
    },
    onError: (error, variables) => {
      setActionNotice({
        containerId: variables.containerId,
        tone: 'error',
        message: error instanceof Error ? error.message : String((error as { message?: string })?.message ?? 'Container action failed.'),
      });
      void refresh();
    },
    onSettled: () => {
      setPendingAction(null);
    },
  });

  return (
    <ContainersScreen
      dockerEnabled={dockerEnabled}
      settingsReady={ready && Boolean(settings.data)}
      enablingDocker={save.isPending}
      enableError={save.isError ? save.error.message : undefined}
      onEnableDocker={() => {
        save.mutate({ dockerEnabled: true });
      }}
      inventory={inventory}
      projects={projectsQuery.data?.projects ?? []}
      selectedContainerId={activeContainerId}
      inspectorTab={inspectorTab}
      onSelectInspectorTab={(nextTab) => {
        setInspectorTab(nextTab);
        if (nextTab === 'details') {
          setLogsPaused(false);
        }
      }}
      logs={logsTargetId ? logsState : undefined}
      onLogFollowChange={(_id, paused) => setLogsPaused(paused)}
      pendingAction={pendingAction}
      actionNotice={actionNotice}
      onContainerAction={(containerId, action) => {
        setSelectedId(containerId);
        setInspectorClosed(false);
        actionMutation.mutate({ containerId, action });
      }}
      onSelectContainer={(id) => {
        setSelectedId(id);
        setInspectorClosed(false);
        setLogsPaused(false);
        setActionNotice(null);
      }}
      onCloseInspector={() => {
        setInspectorClosed(true);
        setLogsPaused(false);
      }}
      detail={
        activeContainerId
          ? {
              data: detailQuery.data,
              isPending: detailQuery.isPending,
              error: detailQuery.isError ? detailQuery.error.message : undefined,
              onRetry: () => void detailQuery.refetch(),
            }
          : undefined
      }
      onRefresh={() => refresh()}
    />
  );
}

export type ContainerDetailState = {
  data?: ContainerDetail;
  isPending?: boolean;
  error?: string;
  onRetry?: () => void;
};

export type ContainerLogsViewState = {
  snapshot: ContainerLogs | null;
  fetching?: boolean;
  loadingEarlier?: boolean;
  error?: string;
  onRetry?: () => void;
  onLoadEarlier?: () => void | Promise<unknown>;
};

export function ContainersScreen({
  dockerEnabled,
  settingsReady = true,
  enablingDocker = false,
  enableError,
  onEnableDocker,
  inventory,
  projects = [],
  selectedContainerId = null,
  inspectorTab,
  initialInspectorTab = 'details',
  logs,
  onSelectInspectorTab,
  onLogFollowChange,
  pendingAction = null,
  actionNotice = null,
  initialTab = 'containers',
  initialSearch = '',
  detail,
  onContainerAction,
  onSelectContainer,
  onCloseInspector,
  onRefresh,
}: {
  dockerEnabled: boolean;
  settingsReady?: boolean;
  enablingDocker?: boolean;
  enableError?: string;
  onEnableDocker?: () => void;
  inventory: ContainerFeed;
  projects?: readonly Project[];
  selectedContainerId?: string | null;
  inspectorTab?: ContainerInspectorTab;
  initialInspectorTab?: ContainerInspectorTab;
  logs?: ContainerLogsViewState;
  onSelectInspectorTab?: (nextTab: ContainerInspectorTab) => void;
  onLogFollowChange?: (containerId: string, paused: boolean) => void;
  pendingAction?: PendingContainerAction | null;
  actionNotice?: ContainerActionNotice | null;
  initialTab?: ContainerInventoryTab;
  initialSearch?: string;
  detail?: ContainerDetailState;
  onContainerAction?: (containerId: string, action: ContainerAction) => void;
  onSelectContainer?: (id: string) => void;
  onCloseInspector?: () => void;
  onRefresh?: () => void | Promise<unknown>;
}) {
  const [tab, setTab] = useState<ContainerInventoryTab>(initialTab);
  const [uncontrolledInspectorTab, setUncontrolledInspectorTab] =
    useState<ContainerInspectorTab>(initialInspectorTab);
  const activeInspectorTab = inspectorTab ?? uncontrolledInspectorTab;
  const selectInspectorTab = useCallback(
    (nextTab: ContainerInspectorTab) => {
      if (inspectorTab === undefined) {
        setUncontrolledInspectorTab(nextTab);
      }
      onSelectInspectorTab?.(nextTab);
    },
    [inspectorTab, onSelectInspectorTab],
  );
  const [search, setSearch] = useState(initialSearch);
  const groupsRef = useRef<HTMLDivElement>(null);

  const projectsById = useMemo(
    () => new Map(projects.map((project) => [project.id, project])),
    [projects],
  );

  const shownSnapshot = inventory.lastUsable ?? (inventory.latest?.adapterStatus === 'available' ? inventory.latest : null);
  const statusSummary = feedStatusSummary(dockerEnabled, inventory);
  const latestBanner = dockerEnabled && inventory.latest ? adapterBannerInfo(inventory.latest) : null;

  const needle = search.trim().toLowerCase();

  const filteredContainers = useMemo(() => {
    const all = shownSnapshot?.containers ?? [];
    if (!needle) return all;
    return all.filter((item) =>
      [
        item.name,
        item.shortId,
        item.image,
        item.state,
        item.statusText,
        item.compose?.project,
        item.compose?.service,
        ...item.ports.map((p) => `${p.hostPort ?? ''}:${p.containerPort}`),
      ].some((val) => val?.toLowerCase().includes(needle)),
    );
  }, [needle, shownSnapshot?.containers]);

  const filteredImages = useMemo(() => {
    const all = shownSnapshot?.images ?? [];
    if (!needle) return all;
    return all.filter((img) =>
      [img.repository, img.tag, img.shortId].some((val) => val.toLowerCase().includes(needle)),
    );
  }, [needle, shownSnapshot?.images]);

  const filteredNetworks = useMemo(() => {
    const all = shownSnapshot?.networks ?? [];
    if (!needle) return all;
    return all.filter((net) =>
      [net.name, net.driver, net.scope, net.shortId, net.composeProject].some((val) =>
        val?.toLowerCase().includes(needle),
      ),
    );
  }, [needle, shownSnapshot?.networks]);

  const filteredVolumes = useMemo(() => {
    const all = shownSnapshot?.volumes ?? [];
    if (!needle) return all;
    return all.filter((vol) =>
      [vol.name, vol.driver, vol.scope, vol.composeProject].some((val) =>
        val?.toLowerCase().includes(needle),
      ),
    );
  }, [needle, shownSnapshot?.volumes]);

  const containerGroups = useMemo(
    () => groupContainers(filteredContainers, projectsById),
    [filteredContainers, projectsById],
  );

  const selectedSummary = useMemo(
    () =>
      selectedContainerId
        ? shownSnapshot?.containers.find((item) => item.id === selectedContainerId) ?? null
        : null,
    [selectedContainerId, shownSnapshot?.containers],
  );

  const containerColumns = useMemo<readonly DataColumn<ContainerSummary>[]>(
    () => [
      {
        id: 'name',
        label: 'Container',
        render: (row) => (
          <div className="container-name-cell">
            <span>{row.name}</span>
            {row.compose?.service && (
              <span className="muted container-submeta">{row.compose.service}</span>
            )}
          </div>
        ),
      },
      {
        id: 'image',
        label: 'Image',
        render: (row) => <span className="container-image-cell">{row.image}</span>,
      },
      {
        id: 'state',
        label: 'State',
        render: (row) => (
          <div className="service-state-cell">
            <StatusIndicator tone={stateTone[row.state]} label={stateLabel[row.state]} />
            {row.health !== 'none' && (
              <StatusIndicator tone={healthTone[row.health]} label={healthLabel[row.health]} />
            )}
          </div>
        ),
      },
      {
        id: 'ports',
        label: 'Ports',
        render: (row) => <span className="tabular">{formatPortSummary(row.ports)}</span>,
      },
      {
        id: 'status',
        label: 'Status',
        render: (row) => <span className="muted">{row.statusText}</span>,
      },
      {
        id: 'action',
        label: 'Action',
        render: (row) => {
          const isBusy = pendingAction?.containerId === row.id;
          if (row.state === 'dead' || row.state === 'removing') {
            return <span className="muted">—</span>;
          }
          const rowAction: ContainerAction =
            row.state === 'running' || row.state === 'paused' || row.state === 'restarting'
              ? 'stop'
              : 'start';
          const label = isBusy && pendingAction
            ? pendingActionLabel(pendingAction.action)
            : rowAction === 'stop'
              ? 'Stop'
              : 'Start';
          return (
            <button
              type="button"
              className={`button ${rowAction === 'start' ? 'primary-button' : 'secondary-button'} service-table-action`}
              disabled={!onContainerAction || Boolean(pendingAction)}
              onClick={() => onContainerAction?.(row.id, rowAction)}
            >
              {label}
            </button>
          );
        },
      },
    ],
    [onContainerAction, pendingAction],
  );

  const imageColumns = useMemo<readonly DataColumn<ImageSummary>[]>(
    () => [
      { id: 'repo', label: 'Repository', render: (img) => <span>{img.repository}</span> },
      { id: 'tag', label: 'Tag', render: (img) => <code>{img.tag}</code> },
      { id: 'id', label: 'ID', render: (img) => <code className="tabular">{img.shortId}</code> },
      { id: 'size', label: 'Size', render: (img) => <span className="tabular">{formatBytes(img.sizeBytes)}</span> },
      {
        id: 'containers',
        label: 'Containers',
        render: (img) => (
          <span className="tabular">{img.containersCount != null ? img.containersCount : 'Unknown'}</span>
        ),
      },
    ],
    [],
  );

  const networkColumns = useMemo<readonly DataColumn<NetworkSummary>[]>(
    () => [
      { id: 'name', label: 'Name', render: (net) => <span>{net.name}</span> },
      { id: 'driver', label: 'Driver', render: (net) => <span>{net.driver}</span> },
      { id: 'scope', label: 'Scope', render: (net) => <span>{net.scope}</span> },
      {
        id: 'compose',
        label: 'Compose project',
        render: (net) => <span className="muted">{net.composeProject ?? '—'}</span>,
      },
      {
        id: 'flags',
        label: 'Flags',
        render: (net) => (
          <span className="muted">
            {[net.internal ? 'internal' : null, net.attachable ? 'attachable' : null]
              .filter(Boolean)
              .join(', ') || 'standard'}
          </span>
        ),
      },
    ],
    [],
  );

  const volumeColumns = useMemo<readonly DataColumn<VolumeSummary>[]>(
    () => [
      { id: 'name', label: 'Name', render: (vol) => <code>{vol.name}</code> },
      { id: 'driver', label: 'Driver', render: (vol) => <span>{vol.driver}</span> },
      { id: 'scope', label: 'Scope', render: (vol) => <span>{vol.scope}</span> },
      {
        id: 'compose',
        label: 'Compose project',
        render: (vol) => <span className="muted">{vol.composeProject ?? '—'}</span>,
      },
      {
        id: 'created',
        label: 'Created',
        render: (vol) => <SampleTime time={vol.createdAt} />,
      },
    ],
    [],
  );

  const dismissInspector = useCallback(() => {
    onCloseInspector?.();
    requestAnimationFrame(() => {
      const region = groupsRef.current;
      if (!region) return;
      const target =
        region.querySelector<HTMLButtonElement>('[data-table-row-button][aria-current="true"]') ??
        visibleTableRowButtons(region)[0];
      target?.focus();
    });
  }, [onCloseInspector]);

  const onWorkbenchKeyDown = useCallback(
    (event: KeyboardEvent<HTMLDivElement>) => {
      if (event.key !== 'Escape' || !selectedSummary) return;
      if (event.defaultPrevented || document.querySelector('dialog[open]')) return;
      event.preventDefault();
      dismissInspector();
    },
    [dismissInspector, selectedSummary],
  );

  const countBadge =
    dockerEnabled && shownSnapshot ? `${shownSnapshot.containers.length} total` : undefined;

  return (
    <div className="containers-workbench" onKeyDown={onWorkbenchKeyDown}>
      <ToolbarSlot title="Containers" badge={countBadge}>
        <RefreshButton
          disabled={!dockerEnabled}
          onRefresh={() => onRefresh?.()}
        />
      </ToolbarSlot>

      {!dockerEnabled ? (
        <div className="containers-disabled-shell">
          <EmptyState
            title="Docker integration is disabled"
            detail="Enable opt-in Docker inventory to inspect local containers, Compose stacks, images, networks, and volumes over the local Docker endpoint."
          >
            <p className="muted">
              DevOS connects locally to <code>/run/docker.sock</code> (or rootless{' '}
              <code>$XDG_RUNTIME_DIR/docker.sock</code> on Linux) or{' '}
              <code>\\.\pipe\docker_engine</code> on Windows using your existing permissions and
              never modifies host groups or runs privileged commands.
            </p>
            {enableError && <ErrorState message={enableError} />}
            <div className="containers-optin-actions">
              <button
                type="button"
                className="button primary-button"
                disabled={!settingsReady || enablingDocker}
                onClick={onEnableDocker}
              >
                {enablingDocker ? 'Enabling…' : 'Enable Docker integration'}
              </button>
              <Link to="/settings" className="text-link">
                Review in Settings
              </Link>
            </div>
          </EmptyState>
        </div>
      ) : (
        <div className="containers-panes">
          {shownSnapshot && (
            <FilterBar
              search={{
                label: 'Filter containers, images, networks, or volumes',
                placeholder: 'Filter name, image, port, or Compose project…',
                value: search,
                onValueChange: setSearch,
              }}
              status={
                needle ? (
                  <span className="muted tabular">
                    {tab === 'containers'
                      ? `${filteredContainers.length} containers`
                      : tab === 'images'
                        ? `${filteredImages.length} images`
                        : tab === 'networks'
                          ? `${filteredNetworks.length} networks`
                          : `${filteredVolumes.length} volumes`}
                  </span>
                ) : null
              }
              trailing={
                <div
                  className="segmented-control container-tabs"
                  role="tablist"
                  aria-label="Docker inventory sections"
                >
                  {tabLabels.map((item) => {
                    const count =
                      item.id === 'containers'
                        ? shownSnapshot.containers.length
                        : item.id === 'images'
                          ? shownSnapshot.images.length
                          : item.id === 'networks'
                            ? shownSnapshot.networks.length
                            : shownSnapshot.volumes.length;
                    return (
                      <button
                        key={item.id}
                        type="button"
                        role="tab"
                        aria-selected={tab === item.id}
                        className="container-tab-button"
                        onClick={() => setTab(item.id)}
                      >
                        {item.label} ({count})
                      </button>
                    );
                  })}
                </div>
              }
            />
          )}

          <div className="services-sampling">
            <div className="services-feeds">
              <StatusIndicator tone={statusSummary.tone} label={statusSummary.label} />
            </div>
            <p className="services-notice muted" role="status">
              {statusSummary.warning ?? 'Read-only Docker inventory · Compose grouped by labels'}
            </p>
            <span className="services-time muted tabular">
              <SampleTime time={shownSnapshot?.sampledAt ?? inventory.latest?.sampledAt} />
            </span>
          </div>

          {latestBanner && (
            <CapabilityBanner
              title={latestBanner.title}
              detail={latestBanner.detail}
              tone={latestBanner.tone}
            />
          )}

          {inventory.failure && !shownSnapshot && (
            <ErrorState message={inventory.failure.message}>
              {onRefresh && (
                <button type="button" className="button secondary-button" onClick={onRefresh}>
                  Try again
                </button>
              )}
            </ErrorState>
          )}

          {shownSnapshot && (
            tab === 'containers' ? (
                <SplitPane
                  inspector={
                    selectedSummary ? (
                      <ContainerInspector
                        summary={selectedSummary}
                        detail={detail}
                        activeTab={activeInspectorTab}
                        onSelectTab={selectInspectorTab}
                        logs={logs}
                        onLogFollowChange={onLogFollowChange}
                        pendingAction={pendingAction}
                        actionNotice={
                          actionNotice?.containerId === selectedSummary.id ? actionNotice : null
                        }
                        onContainerAction={onContainerAction}
                        linkedProject={
                          selectedSummary.compose?.projectId
                            ? projectsById.get(selectedSummary.compose.projectId)
                            : undefined
                        }
                        onClose={dismissInspector}
                      />
                    ) : null
                  }
                >
                  <div
                    ref={groupsRef}
                    className="services-groups containers-groups"
                    onKeyDown={navigateTableRows}
                  >
                    {containerGroups.length === 0 ? (
                      <EmptyState
                        title={
                          needle
                            ? 'No matching containers'
                            : 'No containers found'
                        }
                        detail={
                          needle
                            ? 'Try a different container name, image, port, or Compose project.'
                            : 'Docker Engine reported zero containers on this host.'
                        }
                      />
                    ) : (
                      containerGroups.map((group) => (
                        <details key={group.key} className="services-group" open>
                          <summary className="container-group-summary">
                            <span>
                              {group.title} ({group.rows.length})
                            </span>
                            {group.projectId && (
                              <Link
                                to="/workspace"
                                search={{ project: group.projectId }}
                                className="text-link container-project-link"
                              >
                                <FolderGit2 size={13} aria-hidden="true" />
                                <span>{group.projectName ?? 'Registered project'}</span>
                              </Link>
                            )}
                          </summary>
                          <DataTable
                            label={group.title}
                            columns={containerColumns}
                            rows={group.rows}
                            getRowId={(row) => row.id}
                            selection={{
                              id: selectedSummary?.id ?? '',
                              onSelect: (id) => onSelectContainer?.(id),
                            }}
                          />
                        </details>
                      ))
                    )}
                  </div>
                </SplitPane>
              ) : (
                <div className="containers-resource-scroll">
                  {tab === 'images' &&
                    (filteredImages.length > 0 ? (
                      <DataTable
                        label="Docker images"
                        columns={imageColumns}
                        rows={filteredImages}
                        getRowId={(img) => img.id}
                      />
                    ) : (
                      <EmptyState
                        title={needle ? 'No matching images' : 'No images found'}
                        detail="Docker Engine reported no local images matching this view."
                      />
                    ))}

                  {tab === 'networks' &&
                    (filteredNetworks.length > 0 ? (
                      <DataTable
                        label="Docker networks"
                        columns={networkColumns}
                        rows={filteredNetworks}
                        getRowId={(net) => net.id}
                      />
                    ) : (
                      <EmptyState
                        title={needle ? 'No matching networks' : 'No networks found'}
                        detail="Docker Engine reported no networks matching this view."
                      />
                    ))}

                  {tab === 'volumes' &&
                    (filteredVolumes.length > 0 ? (
                      <DataTable
                        label="Docker volumes"
                        columns={volumeColumns}
                        rows={filteredVolumes}
                        getRowId={(vol) => vol.name}
                      />
                    ) : (
                      <EmptyState
                        title={needle ? 'No matching volumes' : 'No volumes found'}
                        detail="Docker Engine reported no volumes matching this view."
                      />
                    ))}
                </div>
              )
          )}
        </div>
      )}
    </div>
  );
}

function ContainerInspector({
  summary,
  detail,
  activeTab = 'details',
  onSelectTab,
  logs,
  onLogFollowChange,
  pendingAction,
  actionNotice,
  onContainerAction,
  linkedProject,
  onClose,
}: {
  summary: ContainerSummary;
  detail?: ContainerDetailState;
  activeTab?: ContainerInspectorTab;
  onSelectTab?: (tab: ContainerInspectorTab) => void;
  logs?: ContainerLogsViewState;
  onLogFollowChange?: (containerId: string, paused: boolean) => void;
  pendingAction?: PendingContainerAction | null;
  actionNotice?: ContainerActionNotice | null;
  onContainerAction?: (containerId: string, action: ContainerAction) => void;
  linkedProject?: Project;
  onClose: () => void;
}) {
  const tabIdPrefix = useId();
  const detailsTabRef = useRef<HTMLButtonElement>(null);
  const logsTabRef = useRef<HTMLButtonElement>(null);
  const info = detail?.data;
  const ports = info?.ports ?? summary.ports;
  const effectiveState = info?.state ?? summary.state;
  const effectiveHealth = info?.health ?? summary.health;
  const isBusy = pendingAction?.containerId === summary.id;
  const anyActionBusy = Boolean(pendingAction);
  const canOperate = effectiveState !== 'dead' && effectiveState !== 'removing';
  const isRunning =
    effectiveState === 'running' || effectiveState === 'paused' || effectiveState === 'restarting';

  const detailsTabId = `${tabIdPrefix}-details-tab`;
  const logsTabId = `${tabIdPrefix}-logs-tab`;
  const panelId = `${tabIdPrefix}-panel`;

  const onTabKeyDown = useCallback(
    (event: KeyboardEvent<HTMLDivElement>) => {
      let next: ContainerInspectorTab | null = null;
      if (event.key === 'ArrowRight' || event.key === 'ArrowLeft') {
        next = activeTab === 'details' ? 'logs' : 'details';
      } else if (event.key === 'Home') {
        next = 'details';
      } else if (event.key === 'End') {
        next = 'logs';
      }
      if (!next) return;
      event.preventDefault();
      onSelectTab?.(next);
      (next === 'details' ? detailsTabRef.current : logsTabRef.current)?.focus();
    },
    [activeTab, onSelectTab],
  );

  const snapshot = logs?.snapshot ?? null;
  const sessionKey = snapshot?.sessionId || summary.id;
  const [streamFilter, setStreamFilter] = useState<LogStreamFilter>('all');
  const [followBySession, setFollowBySession] = useState<Record<string, boolean>>({});
  const [pausedEndSeqBySession, setPausedEndSeqBySession] = useState<
    Record<string, number | undefined>
  >({});
  const [renderLimitBySession, setRenderLimitBySession] = useState<Record<string, number>>({});
  const [clearedThroughBySession, setClearedThroughBySession] = useState<Record<string, number>>({});
  const [seenSeqBySession, setSeenSeqBySession] = useState<Record<string, number>>({});

  const follow = followBySession[sessionKey] ?? true;
  const renderLimit = renderLimitBySession[sessionKey] ?? DEFAULT_RENDERED_LOG_LINES;
  const clearedThrough = clearedThroughBySession[sessionKey] ?? 0;
  const latestAvailableSequence =
    snapshot?.status === 'available' && snapshot.entries.length > 0
      ? snapshot.entries[snapshot.entries.length - 1].sequence
      : 0;
  const latestServerSequence =
    snapshot?.status === 'available' ? snapshot.lastSequence : latestAvailableSequence;
  const latestSeenTarget = Math.max(latestAvailableSequence, latestServerSequence);
  const streamActive = Boolean(snapshot?.status === 'available' ? snapshot.active : isRunning);

  const setFollow = useCallback(
    (next: boolean) => {
      setFollowBySession((previous) => ({ ...previous, [sessionKey]: next }));
      if (!next) {
        setPausedEndSeqBySession((previous) => ({
          ...previous,
          [sessionKey]: previous[sessionKey] ?? latestAvailableSequence,
        }));
        setSeenSeqBySession((previous) => ({
          ...previous,
          [sessionKey]: previous[sessionKey] ?? latestSeenTarget,
        }));
      } else {
        setPausedEndSeqBySession((previous) =>
          previous[sessionKey] === undefined ? previous : { ...previous, [sessionKey]: undefined },
        );
        setSeenSeqBySession((previous) => ({
          ...previous,
          [sessionKey]: latestSeenTarget,
        }));
      }
      onLogFollowChange?.(summary.id, !next);
    },
    [latestAvailableSequence, latestSeenTarget, onLogFollowChange, sessionKey, summary.id],
  );

  const logComputation = useMemo(() => {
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
          message: formatContainerLogUnavailableMessage(
            snapshot.unavailableReason,
            snapshot.streamError,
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
        viewerState: { kind: 'empty', activeRun: snapshot.active } as LogViewerState,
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
      pausedEndSeq: pausedEndSeqBySession[sessionKey],
      seenSeq: seenSeqBySession[sessionKey],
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
        activeRun: snapshot.active,
      } as LogViewerState,
      clearedCount,
      canClear: uncleared.length > 0,
      unreadBelow,
    };
  }, [
    clearedThrough,
    follow,
    latestAvailableSequence,
    latestServerSequence,
    logs?.error,
    logs?.onRetry,
    pausedEndSeqBySession,
    renderLimit,
    seenSeqBySession,
    sessionKey,
    snapshot,
    streamFilter,
  ]);

  return (
    <InspectorPane
      label={`Container ${summary.name}`}
      layout={activeTab === 'logs' ? 'fill' : 'scroll'}
      onClose={onClose}
    >
      <div className="service-inspector-header">
        <h2>{summary.name}</h2>
        <div className="service-inspector-badges">
          <StatusIndicator tone={stateTone[effectiveState]} label={stateLabel[effectiveState]} />
          {effectiveHealth !== 'none' && (
            <StatusIndicator
              tone={healthTone[effectiveHealth]}
              label={healthLabel[effectiveHealth]}
            />
          )}
          <code className="muted tabular">{summary.shortId}</code>
        </div>
        {summary.compose && (
          <p className="muted container-compose-meta">
            <Layers size={13} aria-hidden="true" />
            <span>
              Compose: <strong>{summary.compose.project}</strong>
              {summary.compose.service ? ` / ${summary.compose.service}` : ''}
            </span>
          </p>
        )}
        {linkedProject && (
          <Link to="/workspace" search={{ project: linkedProject.id }} className="text-link">
            <FolderGit2 size={14} aria-hidden="true" />
            <span>Open {linkedProject.name} in Workspace</span>
          </Link>
        )}

        {canOperate && (
          <div className="service-inspector-actions">
            {!isRunning && (
              <button
                type="button"
                className="button primary-button"
                disabled={!onContainerAction || anyActionBusy}
                onClick={() => onContainerAction?.(summary.id, 'start')}
              >
                <Play size={14} aria-hidden="true" />
                <span>{isBusy && pendingAction?.action === 'start' ? 'Starting…' : 'Start'}</span>
              </button>
            )}
            {isRunning && (
              <button
                type="button"
                className="button secondary-button"
                disabled={!onContainerAction || anyActionBusy}
                onClick={() => onContainerAction?.(summary.id, 'stop')}
              >
                <Square size={14} aria-hidden="true" />
                <span>{isBusy && pendingAction?.action === 'stop' ? 'Stopping…' : 'Stop'}</span>
              </button>
            )}
            <button
              type="button"
              className="button secondary-button"
              disabled={!onContainerAction || anyActionBusy}
              onClick={() => onContainerAction?.(summary.id, 'restart')}
            >
              <RotateCw size={14} aria-hidden="true" />
              <span>
                {isBusy && pendingAction?.action === 'restart' ? 'Restarting…' : 'Restart'}
              </span>
            </button>
          </div>
        )}

        <div
          className="service-inspector-tabs"
          role="tablist"
          aria-label="Container inspector view"
          onKeyDown={onTabKeyDown}
        >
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

        {actionNotice &&
          (actionNotice.tone === 'error' ? (
            <ErrorState message={actionNotice.message} />
          ) : (
            <p className="service-form-feedback selectable" role="status">
              {actionNotice.message}
            </p>
          ))}
      </div>

      {activeTab === 'logs' ? (
        <div
          id={panelId}
          role="tabpanel"
          aria-labelledby={logsTabId}
          className="container-inspector-logs-panel"
        >
          <LogViewer
            label={`Logs for ${summary.name}`}
            state={logComputation.viewerState}
            streamFilter={streamFilter}
            onStreamFilterChange={setStreamFilter}
            follow={follow}
            onFollowChange={setFollow}
            canFollow={streamActive}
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
              setFollow(false);
              setRenderLimitBySession((previous) => ({
                ...previous,
                [sessionKey]: Math.min(
                  MAX_CLIENT_LOG_ENTRIES,
                  (previous[sessionKey] ?? DEFAULT_RENDERED_LOG_LINES) +
                    DEFAULT_RENDERED_LOG_LINES,
                ),
              }));
            }}
            onLoadEarlierServer={() => {
              setFollow(false);
              setRenderLimitBySession((previous) => ({
                ...previous,
                [sessionKey]: Math.min(
                  MAX_CLIENT_LOG_ENTRIES,
                  (previous[sessionKey] ?? DEFAULT_RENDERED_LOG_LINES) + EARLIER_LOG_FETCH_LIMIT,
                ),
              }));
              void logs?.onLoadEarlier?.();
            }}
            clearedCount={logComputation.clearedCount}
            canClear={logComputation.canClear}
            onClearView={() => {
              if (!snapshot || snapshot.status !== 'available') return;
              setPausedEndSeqBySession((previous) =>
                previous[sessionKey] === undefined
                  ? previous
                  : { ...previous, [sessionKey]: undefined },
              );
              setSeenSeqBySession((previous) => ({
                ...previous,
                [sessionKey]: snapshot.lastSequence,
              }));
              setClearedThroughBySession((previous) => ({
                ...previous,
                [sessionKey]: snapshot.lastSequence,
              }));
            }}
            onRestoreCleared={() => {
              setClearedThroughBySession((previous) => ({ ...previous, [sessionKey]: 0 }));
            }}
            droppedLines={snapshot?.status === 'available' ? snapshot.droppedLines : 0}
            droppedBytes={snapshot?.status === 'available' ? snapshot.droppedBytes : 0}
            maxBytes={snapshot?.status === 'available' ? snapshot.maxBytes : 1_048_576}
            truncatedLines={snapshot?.status === 'available' ? snapshot.truncatedLines : 0}
            redactedCount={snapshot?.status === 'available' ? snapshot.redactedCount : 0}
            gapBeforeCursor={Boolean(snapshot?.status === 'available' && snapshot.gapBeforeCursor)}
            staleError={snapshot ? logs?.error : undefined}
            loadingText="Loading container logs…"
            emptyActiveText="No log output yet. Waiting for container stdout or stderr…"
            emptyInactiveText="This container has no retained stdout or stderr output."
            earlierBufferText="Earlier retained lines exist in the 1 MiB container buffer"
            footerNote="In-memory only (1 MiB/container) · Redaction is best-effort; avoid logging secrets."
            unitLabel="per container"
          />
        </div>
      ) : (
        <div id={panelId} role="tabpanel" aria-labelledby={detailsTabId}>

      <dl className="socket-details">
        <dt>Image</dt>
        <dd>{info?.image ?? summary.image}</dd>
        <dt>Status</dt>
        <dd>{summary.statusText}</dd>
        <dt>Command</dt>
        <dd className="selectable">
          {info ? (info.command.length > 0 ? info.command.join(' ') : '—') : summary.commandPreview || '—'}
        </dd>
        {info?.workingDir && (
          <>
            <dt>Container dir</dt>
            <dd>{info.workingDir}</dd>
          </>
        )}
        {info?.restartPolicy && (
          <>
            <dt>Restart policy</dt>
            <dd>
              {info.restartPolicy}
              {info.restartMaxRetries ? ` (max ${info.restartMaxRetries})` : ''}
            </dd>
          </>
        )}
        {info?.networkMode && (
          <>
            <dt>Network mode</dt>
            <dd>{info.networkMode}</dd>
          </>
        )}
        {info?.exitCode != null && (
          <>
            <dt>Exit code</dt>
            <dd className="tabular">{info.exitCode}</dd>
          </>
        )}
        {info?.startedAt && (
          <>
            <dt>Started</dt>
            <dd>
              <SampleTime time={info.startedAt} />
            </dd>
          </>
        )}
        {info?.finishedAt && (
          <>
            <dt>Finished</dt>
            <dd>
              <SampleTime time={info.finishedAt} />
            </dd>
          </>
        )}
      </dl>

      {detail?.error && (
        <ErrorState message={detail.error}>
          {detail.onRetry && (
            <button type="button" className="button secondary-button" onClick={detail.onRetry}>
              Retry inspect
            </button>
          )}
        </ErrorState>
      )}
      {detail?.isPending && !info && <p className="muted">Loading container details…</p>}

      <section className="workspace-inspector-section" aria-label="Ports">
        <h3>
          <Box size={14} aria-hidden="true" /> Ports ({ports.length})
        </h3>
        {ports.length === 0 ? (
          <p className="muted">No published or exposed ports.</p>
        ) : (
          <ul className="container-detail-list">
            {ports.map((port, idx) => (
              <li key={`${port.containerPort}-${port.protocol}-${port.hostPort ?? 'int'}-${idx}`}>
                <code className="tabular">
                  {port.hostPort != null
                    ? `${port.hostIp ?? '*'}:${port.hostPort} → ${port.containerPort}/${port.protocol}`
                    : `${port.containerPort}/${port.protocol} (internal)`}
                </code>
              </li>
            ))}
          </ul>
        )}
      </section>

      {info && (
        <>
          <section className="workspace-inspector-section" aria-label="Networks">
            <h3>
              <Network size={14} aria-hidden="true" /> Networks ({info.networks.length})
            </h3>
            {info.networks.length === 0 ? (
              <p className="muted">No attached networks.</p>
            ) : (
              <ul className="container-detail-list">
                {info.networks.map((net) => (
                  <li key={net.networkName}>
                    <strong>{net.networkName}</strong>{' '}
                    <span className="muted tabular">
                      {[net.ipv4Address, net.ipv6Address].filter(Boolean).join(' · ') || 'no IP'}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </section>

          <section className="workspace-inspector-section" aria-label="Mounts">
            <h3>
              <HardDrive size={14} aria-hidden="true" /> Mounts ({info.mounts.length})
            </h3>
            {info.mounts.length === 0 ? (
              <p className="muted">No mounts configured.</p>
            ) : (
              <ul className="container-detail-list">
                {info.mounts.map((mount, idx) => (
                  <li key={`${mount.kind}-${mount.destination}-${idx}`}>
                    <code>{mount.destination}</code>{' '}
                    <span className="muted">
                      ({mount.kind}
                      {mount.volumeName ? `: ${mount.volumeName}` : ''} ·{' '}
                      {mount.readOnly ? 'ro' : 'rw'})
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </section>

          <section className="service-env-section" aria-label="Environment names">
            <h3>Environment names ({info.envPreview.visibleNames.length})</h3>
            <p className="muted">
              Values are never exposed ({info.envPreview.redactedCount} sensitive variable
              {info.envPreview.redactedCount === 1 ? '' : 's'} filtered).
            </p>
            {info.envPreview.visibleNames.length > 0 && (
              <div className="service-env-names selectable">
                {info.envPreview.visibleNames.join(', ')}
              </div>
            )}
          </section>
        </>
      )}
        </div>
      )}
    </InspectorPane>
  );
}
