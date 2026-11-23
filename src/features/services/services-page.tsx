import { memo, useCallback, useId, useMemo, useRef, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Info } from 'lucide-react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { CapabilityBanner } from '../../components/ui/capability-banner';
import { DataTable, navigateTableRows, visibleTableRowButtons, type DataColumn } from '../../components/ui/data-table';
import { FilterBar } from '../../components/ui/filter-bar';
import { RefreshButton } from '../../components/ui/refresh-button';
import { InspectorPane, SplitPane } from '../../components/ui/split-pane';
import { StatusIndicator } from '../../components/ui/status-indicator';
import type {
  ListenerIssueCode, ListenerRow, ListenerSnapshot, ProcessAttribution, ProcessSnapshot,
} from '../../ipc/listeners';
import type { Feed } from './listener-monitor';
import { useListenerMonitor } from './listener-provider';
import { workspaceProjects } from '../workspace/workspace-data';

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

const socketColumns: readonly DataColumn<PortEntry>[] = [
  { id: 'port', label: 'Port', render: ({ row }) => <span className="tabular">Port {row.localPort}</span> },
  { id: 'scope', label: 'Project / Scope', render: ({ row, projectName, reason }) => (
    <><span>{projectName ?? ownerLabel[row.ownerScope]}</span>
      {reason && <span className="socket-reason muted" title={reason}>{reason}</span>}</>
  ) },
  { id: 'process', label: 'Process', render: ({ process }) => process?.processName ?? 'Unavailable' },
  { id: 'protocol', label: 'Protocol', render: ({ row }) => row.protocol.toUpperCase() },
  { id: 'reach', label: 'Reachability', render: ({ row }) => reach(row) },
  { id: 'address', label: 'Address', render: ({ row }) => <code className="tabular">{row.localAddress}</code> },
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

export function ServicesScreen({ endpoints, owners, refresh, projects, registryFailed = false, search = '', onSearch }: {
  endpoints: Feed<ListenerSnapshot>;
  owners: Feed<ProcessSnapshot>;
  refresh: () => Promise<void>;
  projects?: ReadonlyMap<string, string>;
  registryFailed?: boolean;
  search?: string;
  onSearch?: (value: string) => void;
}) {
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [inspectorClosed, setInspectorClosed] = useState(false);
  const region = useRef<HTMLDivElement>(null);
  const chooseRow = useCallback((id: string) => {
    setSelectedId(id);
    setInspectorClosed(false);
  }, []);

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
  const selected = projectPorts.find(({ row }) => row.id === selectedId) ??
    myOther.find(({ row }) => row.id === selectedId) ?? system.find(({ row }) => row.id === selectedId) ??
    projectPorts[0] ?? myOther[0] ?? system[0];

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
  const badge = query ? (valid && (matches > 0 || complete) ? matchCount : undefined)
    : shown ? listenerCount : undefined;
  const warning = listener.warning ?? attribution.warning;
  const invalidPort = Boolean(query && !valid);
  const searchFeedback = invalidPort ? 'Enter a port from 1 to 65535.' : badge ?? 'No verified matches to display';
  const notice = warning ?? (invalidPort ? searchFeedback : undefined);

  function closeInspector() {
    setInspectorClosed(true);
    if (!region.current) return;
    const buttons = visibleTableRowButtons(region.current);
    (buttons.find((button) => button.getAttribute('aria-current') === 'true') ?? buttons[0] ?? region.current).focus();
  }

  return (
    <>
      <ToolbarSlot title="Services" badge={badge}>
        <RefreshButton label="Refresh ports" aria-disabled={!active} onRefresh={refresh} />
      </ToolbarSlot>

      <section className="services-workbench" aria-label="Listening ports">
        <FilterBar search={{
          id: 'port-search',
          label: 'Find a port',
          inputMode: 'numeric',
          placeholder: 'Port 3000…',
          'aria-invalid': invalidPort || undefined,
          'aria-describedby': query ? 'port-search-status' : undefined,
          value: search,
          onValueChange: (value) => onSearch?.(value),
        }}
          status={<span id="port-search-status" className="sr-only" role="status">{query && searchFeedback}</span>}
          trailing={
            <div className="services-feeds">
              <StatusIndicator label={listener.label} tone={listener.tone} />
              <StatusIndicator label={attribution.label} tone={attribution.tone} />
              <ScopeInfo endpoints={endpoints} owners={owners} />
            </div>
          } />

        <div className="services-sampling">
          <div className="services-notice" title={notice}>
            {notice ? <CapabilityBanner title={notice} tone={warning ? (listener.warning ? listener.tone : attribution.tone) : 'warning'} />
              : <p className="muted tabular">Processes <SampleTime time={owners.latest?.sampledAt} /></p>}
          </div>
          <p className="services-time muted tabular">Listeners <SampleTime time={shown?.sampledAt ?? endpoints.latest?.sampledAt} /></p>
        </div>

        <div className="services-panes" onKeyDown={(event) => {
          if (event.key === 'Escape' && selected && !inspectorClosed) {
            event.preventDefault();
            closeInspector();
          }
        }}>
          <SplitPane inspector={selected && !inspectorClosed && (
            <SocketInspector entry={selected} owners={owners} onClose={closeInspector} />
          )}>
            <div className="services-groups" role="region" aria-label="Listening socket groups" tabIndex={0}
              ref={region} onKeyDown={navigateTableRows}>
              {query && matches === 0 ? (
                <p className="services-empty muted">{valid && complete ? 'No listening sockets on that port' : 'No verified matches to display'}</p>
              ) : (
                <>
                  <SocketGroup key={'projects:' + query} label="Project dev servers" rows={projectPorts} open
                    selectedId={selected?.row.id ?? ''} onSelect={chooseRow}
                    empty={complete && !listeners.length ? 'No listening ports in the last sample'
                      : owners.latest ? 'No listening ports matched to registered projects' : 'Waiting for process attribution'} />
                  <SocketGroup key={'other:' + query} label="My other ports" rows={myOther} open={Boolean(query && myOther.length)}
                    selectedId={selected?.row.id ?? ''} onSelect={chooseRow} empty="No other matching ports" />
                  <SocketGroup key={'system:' + query} label="System / other users" rows={system} open={Boolean(query && system.length)}
                    selectedId={selected?.row.id ?? ''} onSelect={chooseRow} empty="No matching system or other-user ports" />
                </>
              )}
            </div>
          </SplitPane>
        </div>
      </section>
    </>
  );
}

export function ServicesPage() {
  const [search, setSearch] = useState('');
  const registry = useQuery(workspaceProjects);
  const projects = useMemo(() => registry.data && new Map(registry.data.projects
    .filter((project) => project.rootState === 'available')
    .map(({ id, name }) => [id, name])), [registry.data]);
  return <ServicesScreen {...useListenerMonitor()} projects={projects}
    registryFailed={registry.isError} search={search} onSearch={setSearch} />;
}
