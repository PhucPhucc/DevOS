import { memo, useCallback } from 'react';
import { Link } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowRight, FolderPlus } from 'lucide-react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { RefreshButton } from '../../components/ui/refresh-button';
import { StatusIndicator } from '../../components/ui/status-indicator';
import { StorageStatus } from '../../components/ui/storage-status';
import type { ListenerCounts } from '../../ipc/listeners';
import type { Project } from '../../ipc/workspace';
import { storageFeedback, useSettingsStorage, type StorageFeedback } from '../settings/settings-storage';
import { formatBytes, HistoryChart, metricFeedback } from '../system/system-display';
import type { MonitorData } from '../system/system-monitor';
import { useSystemMonitor } from '../system/system-provider';
import { displayPath, workspaceMutationOptions, workspaceProjects } from '../workspace/workspace-data';
import { useOverviewListenerCounts } from './overview-data';

const listenerGroups = [
  ['tcp4', 'TCP IPv4'], ['tcp6', 'TCP IPv6'], ['udp4', 'UDP IPv4'], ['udp6', 'UDP IPv6'],
] as const;

type Read<T> = { data?: T; error?: string };

type OverviewProps = {
  workspace: Read<Project[]>;
  listeners: Read<ListenerCounts>;
  system: MonitorData;
  storage: StorageFeedback;
  registration?: { pending: boolean; feedback?: string; error?: string };
  refreshing?: boolean;
  onRegister: () => void;
  onRefresh: () => void | Promise<unknown>;
};

function SampleTime({ sampledAt, compact = false }: { sampledAt?: string; compact?: boolean }) {
  return sampledAt
    ? <time dateTime={sampledAt} title={sampledAt}>{sampledAt.slice(compact ? 11 : 0, 19).replace('T', ' ')} UTC</time>
    : <span>No sample yet</span>;
}

const WorkspaceSummary = memo(function WorkspaceSummary({ projects, error, pending, result, registerError, onRegister }: {
  projects?: Project[];
  error?: string;
  pending?: boolean;
  result?: string;
  registerError?: string;
  onRegister: () => void;
}) {
  return (
    <section className="overview-panel" aria-labelledby="overview-workspace">
      <header className="overview-panel-heading">
        <h2 id="overview-workspace">Workspace</h2>
        <button type="button" className="button primary-button" disabled={!projects || pending} onClick={onRegister}>
          <FolderPlus size={15} aria-hidden="true" />Register project
        </button>
      </header>
      <p className="overview-value"><span className="sr-only">Registered projects </span>{projects?.length ?? 'Unknown'}
        {projects && <span>{projects.length === 1 ? ' project' : ' projects'}</span>}</p>
      <div className="overview-feedback-slot">
        {error && <p className="overview-feedback" role="alert">{projects ? 'Stale · ' + error : error}</p>}
        {registerError ? <p className="overview-feedback" role="alert">{registerError}</p>
          : (pending || result) && <p role="status" className="muted">{pending ? 'Registering project…' : result}</p>}
      </div>
      <div className="overview-project-slot">
        {projects?.length ? (
          <ul className="overview-projects" aria-label="Recently registered projects">
            {projects.slice(-5).reverse().map((project) => {
              const path = displayPath(project.canonicalPath);
              return (
                <li key={project.id}>
                  <Link to="/workspace" search={{ project: project.id }} title={path}>
                    <span>{displayPath(project.name)}</span>
                    <ArrowRight size={14} aria-hidden="true" />
                  </Link>
                </li>
              );
            })}
          </ul>
        ) : projects && <p className="muted">No registered projects</p>}
      </div>
    </section>
  );
});

const ListenerSummary = memo(function ListenerSummary({ counts, error }: { counts?: ListenerCounts; error?: string }) {
  const tables = listenerGroups.map(([source, label]) => ({ label, table: counts?.tables.find((entry) => entry.source === source) }));
  const complete = tables.every(({ table }) => table?.status === 'complete' && table.observedCount != null);
  const observed = tables.flatMap(({ table }) => table && table.status !== 'unavailable' && table.observedCount != null
    ? [table.observedCount] : []);
  const total = observed.reduce((sum, count) => sum + count, 0);
  return (
    <section className="overview-panel" aria-labelledby="overview-listeners">
      <header className="overview-panel-heading">
        <h2 id="overview-listeners">Listening ports</h2>
        <Link to="/services" className="text-link">Open Services <ArrowRight size={14} aria-hidden="true" /></Link>
      </header>
      <p className="overview-value"><span className="sr-only">Total sockets </span>{complete ? total
        : observed.length ? 'At least ' + total : 'Unknown'}
        {complete && <span>{total === 1 ? ' socket' : ' sockets'}</span>}</p>
      <div className="overview-feedback-slot">
        {error && <p className="overview-feedback" role="alert">{observed.length ? 'Stale · ' + error : error}</p>}
        {counts && !complete && <p className="muted">{observed.length ? 'Partial listener inventory' : 'Listener data unavailable'}</p>}
      </div>
      <dl className="overview-listener-groups tabular">
        {tables.map(({ label, table }) => (
          <div key={label}>
            <dt>{label}</dt>
            <dd>{table?.status === 'complete' ? table.observedCount ?? 'Unknown'
              : table?.status === 'partial' && table.observedCount != null ? table.observedCount + ' observed' : 'Unknown'}</dd>
          </div>
        ))}
      </dl>
      <p className="muted overview-namespace">Counts cover DevOS’s network namespace. Separate container and Flatpak namespaces are excluded.</p>
      <p className="muted overview-time tabular"><SampleTime sampledAt={counts?.sampledAt} /></p>
    </section>
  );
});

function SystemSummary({ data }: { data: MonitorData }) {
  const cpu = data.cpu?.reading;
  const memory = data.memory?.reading;
  const metrics = [
    { title: 'CPU', field: 'cpuPercent', value: cpu ? cpu.usagePercent.toFixed(1) + '%' : 'Unknown', ...metricFeedback(data, 'cpu') },
    { title: 'RAM', field: 'memoryPercent', value: memory ? formatBytes(memory.usedBytes) : 'Unknown',
      total: memory ? formatBytes(memory.totalBytes) : undefined, ...metricFeedback(data, 'memory') },
  ] as const;
  return (
    <section className="overview-panel" aria-labelledby="overview-system">
      <header className="overview-panel-heading">
        <h2 id="overview-system">System</h2>
        <Link to="/system" className="text-link">Open System <ArrowRight size={14} aria-hidden="true" /></Link>
      </header>
      <dl className="overview-system-metrics tabular">
        {metrics.map((metric) => {
          const status = metric.stale ? 'Stale · ' + metric.status : metric.status;
          return (
            <div key={metric.field}>
              <dt>{metric.title}</dt>
              <dd className="overview-value">{metric.value}{'total' in metric && metric.total && <span> / {metric.total}</span>}</dd>
              <dd className="overview-metric-status" title={status}>
                <StatusIndicator tone={metric.stale ? 'warning' : metric.value === 'Unknown' ? 'neutral' : 'success'} label={status} />
              </dd>
              <dd><HistoryChart compact history={data.history} field={metric.field} label={metric.title + ' utilization history, 0 to 100 percent.'} /></dd>
              <dd className="muted overview-time"><SampleTime sampledAt={metric.sampledAt} compact /></dd>
            </div>
          );
        })}
      </dl>
    </section>
  );
}

export function OverviewScreen({ workspace, listeners, system, storage, registration, refreshing, onRegister, onRefresh }: OverviewProps) {
  return (
    <>
      <ToolbarSlot title="Overview">
        <RefreshButton title="Refresh Overview (Ctrl+R)" disabled={refreshing} onRefresh={onRefresh} />
      </ToolbarSlot>
      <div className="overview-grid">
        <WorkspaceSummary projects={workspace.data} error={workspace.error} pending={registration?.pending}
          result={registration?.feedback} registerError={registration?.error} onRegister={onRegister} />
        <ListenerSummary counts={listeners.data} error={listeners.error} />
        <SystemSummary data={system} />
        <section className="overview-panel" aria-labelledby="overview-storage">
          <header className="overview-panel-heading">
            <h2 id="overview-storage">Local capabilities</h2>
            <Link to="/settings" className="text-link">Open Settings <ArrowRight size={14} aria-hidden="true" /></Link>
          </header>
          <h3>Settings storage</h3>
          <StorageStatus feedback={storage.status === 'loading' ? { ...storage, title: 'Unknown' } : storage} />
        </section>
      </div>
    </>
  );
}

export function OverviewPage() {
  const client = useQueryClient();
  const workspace = useQuery(workspaceProjects);
  const listeners = useOverviewListenerCounts();
  const { data: system, refresh: refreshSystem } = useSystemMonitor();
  const storage = useSettingsStorage();
  const registration = useMutation(workspaceMutationOptions(client, () => {}));
  const register = registration.mutate;
  const onRegister = useCallback(() => register({ kind: 'register' }), [register]);
  const outcome = registration.data?.outcome;
  const feedback = outcome === 'registered' ? 'Project registered.'
    : outcome === 'alreadyRegistered' ? 'Project is already registered.' : undefined;
  const refreshing = workspace.isFetching || system.fetching ||
    storage.capability.isFetching || storage.settings.isFetching;

  return (
    <OverviewScreen workspace={{ data: workspace.data?.projects, error: workspace.error?.message }}
      listeners={{ data: listeners.data, error: listeners.error?.message }}
      system={system} storage={storageFeedback(storage.capability)}
      registration={{ pending: registration.isPending, feedback, error: registration.error?.message }}
      refreshing={refreshing} onRegister={onRegister} onRefresh={() => Promise.all([
        workspace.refetch({ cancelRefetch: false }),
        listeners.refresh(),
        storage.refresh(),
        system.active ? refreshSystem() : undefined,
      ])} />
  );
}
