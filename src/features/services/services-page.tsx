import { useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { RefreshCw } from 'lucide-react';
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

function SampleTime({ time }: { time?: string }) {
  return time ? <time dateTime={time}>{time.slice(0, 19).replace('T', ' ')} UTC</time> : <span>No sample yet</span>;
}

function listenerStatus(feed: Feed<ListenerSnapshot>) {
  const issues = feed.latest?.issues ?? [];
  if (!feed.active) return feed.lastUsable ? 'Stale · Paused' : 'Paused';
  if (feed.failure) return feed.lastUsable ? `Stale · ${feed.failure.message}` : feed.failure.message;
  if (!feed.latest) return 'Loading listening ports';
  if (feed.awaitingFresh && feed.lastUsable) return 'Stale · Waiting for a fresh sample';
  if (feed.latest.sampledAt !== feed.lastUsable?.sampledAt) return feed.lastUsable
    ? 'Stale · Listener data unavailable' : 'Listener data unavailable';
  if (issues.length) return 'Partial listener inventory';
  const count = feed.latest.listeners.length;
  return count === 1 ? '1 listening socket' : `${count} listening sockets`;
}

function reach(row: ListenerRow) {
  if (row.localAddress === '::1' || row.localAddress.startsWith('127.') ||
      row.localAddress.startsWith('::ffff:127.')) return 'This computer only';
  if (row.isWildcard) return 'Reachable on the network';
  return 'Bound to a network interface';
}

type PortEntry = { row: ListenerRow; process?: ProcessAttribution; projectName?: string; reason?: string };

function PortList({ entries }: { entries: PortEntry[] }) {
  return (
    <ul className="service-port-list">
      {entries.map(({ row, process, projectName, reason }) => (
        <li key={row.id} className="service-port">
          <div className="service-port-summary">
            <strong>{projectName ?? process?.processName ?? `${row.protocol.toUpperCase()} socket`}</strong>
            <span className="service-port-number">Port {row.localPort}</span>
            <span className="muted">{reach(row)}</span>
          </div>
          {reason && <p className="muted service-port-reason">{reason}</p>}
          <details className="service-port-details">
            <summary>Technical details</summary>
            <dl>
              <dt>Protocol</dt><dd>{row.protocol.toUpperCase()} {row.protocol === 'tcp' ? 'listener' : 'bound socket'}</dd>
              <dt>Address</dt><dd className="socket-address">{row.localAddress} ({row.addressFamily === 'ipv4' ? 'IPv4' : 'IPv6'})</dd>
              <dt>Socket inode</dt><dd>{row.inode ?? 'Unavailable'}</dd>
              <dt>Socket UID</dt><dd>{row.ownerUid ?? 'Unavailable'}</dd>
              <dt>Process</dt><dd>{process?.processName ?? 'Unavailable'}{process?.pid != null ? ` · PID ${process.pid}` : ''}</dd>
              {process?.issue && <><dt>Process status</dt><dd>{issueText[process.issue]}</dd></>}
            </dl>
          </details>
        </li>
      ))}
    </ul>
  );
}

export function ServicesScreen({ endpoints, owners, refresh, projects, registryFailed, search = '', onSearch }: {
  endpoints: Feed<ListenerSnapshot>;
  owners: Feed<ProcessSnapshot>;
  refresh: () => Promise<void>;
  projects?: ReadonlyMap<string, string>;
  registryFailed?: boolean;
  search?: string;
  onSearch?: (value: string) => void;
}) {
  const shown = endpoints.lastUsable;
  const listenerIssues = endpoints.latest?.issues ?? [];
  const attribution = new Map(owners.latest?.processes.map((process) => [process.id, process]));
  const processIssues = owners.latest?.issues ?? [];
  const processStatus = !owners.active ? 'Process attribution paused'
    : owners.failure ? `${owners.latest ? 'Stale · ' : ''}${owners.failure.message}`
      : owners.awaitingFresh || !owners.latest ? 'Sampling processes'
        : processIssues.length > 0 ? 'Process scan has gaps' : 'Process scan complete';

  const query = search.trim();
  const port = Number(query);
  const valid = /^\d+$/.test(query) && port >= 1 && port <= 65_535;
  const rows = (shown?.listeners ?? []).filter((row) => !query || (valid && row.localPort === port));
  const projectPorts: PortEntry[] = [];
  const myOther: PortEntry[] = [];
  const system: PortEntry[] = [];
  for (const row of rows) {
    const process = attribution.get(row.id);
    if (row.ownerScope !== 'mine') {
      system.push({ row, process, reason: row.ownerScope === 'unknown' ? 'Socket UID unavailable'
        : !process?.pid ? 'Process belongs to another user or is inaccessible' : undefined });
      continue;
    }
    const projectName = process?.projectId ? projects?.get(process.projectId) : undefined;
    if (projectName) {
      projectPorts.push({ row, process, projectName });
      continue;
    }
    const issue = process?.projectMatchReason ?? row.socketIdentityIssue ?? process?.issue;
    const reason = issue ? issueText[issue] : registryFailed ? 'Project registry unavailable'
      : process?.projectId ? (projects ? 'Registered project unavailable' : 'Loading project name')
        : owners.active ? 'Waiting for process attribution' : 'Process attribution paused';
    myOther.push({ row, process, reason });
  }
  const complete = shown?.tables.every(({ status }) => status === 'complete') &&
    endpoints.latest?.sampledAt === shown.sampledAt && !endpoints.failure;
  const searchMessage = query && !valid ? 'Enter a port from 1 to 65535.'
    : query ? (rows.length === 1 ? '1 matching socket' : `${rows.length} confirmed matches`) : 'Search by exact port number.';

  return (
    <>
      <div className="page-heading">
        <div>
          <h1 tabIndex={-1}>Services</h1>
          <p className="muted">Inspect local TCP listeners and bound UDP sockets.</p>
        </div>
        <button type="button" className="button secondary-button"
          aria-busy={endpoints.fetching} aria-disabled={!endpoints.active}
          onClick={() => void refresh()}
        >
          <RefreshCw size={15} aria-hidden="true" />Refresh ports
        </button>
      </div>

      <section className="panel services-panel" aria-labelledby="listener-heading">
        <div className="services-panel-heading">
          <h2 id="listener-heading">Listening ports</h2>
          <p className="muted">
            This list shows sockets visible in DevOS’s network namespace. A Docker-published port may appear as{' '}
            <code>docker-proxy</code> or may have no host listener here. Sockets in separate container or Flatpak
            network namespaces are outside this list.
          </p>
        </div>

        <div className="services-status">
          <div>
            <p role="status" className="services-state">{listenerStatus(endpoints)}</p>
            <p className="muted services-time"><SampleTime time={shown?.sampledAt ?? endpoints.latest?.sampledAt} /></p>
          </div>
          <div>
            <p role="status" className="services-state">{processStatus}</p>
            <p className="muted services-time"><SampleTime time={owners.latest?.sampledAt} /></p>
          </div>
        </div>

        <div className="services-issues" role="group" aria-label="Sampling details" tabIndex={0}>
          <p className="muted">Port reads slow while unfocused. Process and project matches refresh only while focused. Network labels describe bind scope. Firewalls and routing still apply.</p>
          {listenerIssues.map(({ source, code, affectedCount }) =>
            <p key={`${source}:${code}`}>{tableName[source]} · {issueText[code]} ({affectedCount})</p>,
          )}
          {processIssues.map(({ source, code, affectedCount }) =>
            <p key={`${source}:${code}`}>Process scan · {issueText[code]} ({affectedCount})</p>,
          )}
        </div>

        <div className="services-search">
          <label htmlFor="port-search">Find a port</label>
          <input id="port-search" type="search" inputMode="numeric" placeholder="e.g. 3000"
            aria-describedby="port-search-status" value={search} onChange={(event) => onSearch?.(event.currentTarget.value)} />
          <p id="port-search-status" className="muted" role="status">{searchMessage}</p>
        </div>

        <div className="services-table-scroll services-groups" role="region" aria-label="Listening socket groups" tabIndex={0}>
          {query && rows.length === 0 ? (
            <p className="muted">{valid && complete ? 'No listening sockets on that port' : 'No verified matches to display'}</p>
          ) : (
            <>
              <section aria-labelledby="dev-servers-heading">
                <h3 id="dev-servers-heading">Project dev servers</h3>
                {projectPorts.length ? <PortList entries={projectPorts} /> : <p className="muted">
                  {complete && !shown?.listeners.length ? 'No listening ports in the last sample'
                    : owners.latest ? 'No listening ports matched to registered projects'
                      : 'Waiting for process attribution'}
                </p>}
              </section>
              <details className="services-group" open={query && myOther.length ? true : undefined}>
                <summary>My other ports <span className="muted">({myOther.length})</span></summary>
                {myOther.length ? <PortList entries={myOther} /> : <p className="muted">No other matching ports</p>}
              </details>
              <details className="services-group" open={query && system.length ? true : undefined}>
                <summary>System / other users <span className="muted">({system.length})</span></summary>
                {system.length ? <PortList entries={system} /> : <p className="muted">No matching system or other-user ports</p>}
              </details>
            </>
          )}
        </div>
      </section>
    </>
  );
}

export function ServicesPage() {
  const [search, setSearch] = useState('');
  const registry = useQuery(workspaceProjects);
  const projects = registry.data && new Map(registry.data.projects
    .filter((project) => project.rootState === 'available')
    .map(({ id, name }) => [id, name]));
  return <ServicesScreen {...useListenerMonitor()} projects={projects}
    registryFailed={registry.isError} search={search} onSearch={setSearch} />;
}
