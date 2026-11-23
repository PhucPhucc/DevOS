import { RefreshCw } from 'lucide-react';
import type {
  ListenerIssueCode, ListenerRow, ListenerSnapshot, ProcessAttribution, ProcessSnapshot,
} from '../../ipc/listeners';
import type { Feed } from './listener-monitor';
import { useListenerMonitor } from './listener-provider';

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

function ProcessCell({ process, listener, sampled }: {
  process?: ProcessAttribution;
  listener: ListenerRow;
  sampled: boolean;
}) {
  const reason = listener.socketIdentityIssue ?? process?.issue;
  return (
    <td>
      <span>{process?.processName ?? (process?.pid == null ? 'Unknown' : `PID ${process.pid}`)}</span>
      <small className="muted">
        {reason ? issueText[reason] : process?.pid != null
          ? `PID ${process.pid}` : sampled ? 'Awaiting next scan' : 'Awaiting scan'}
      </small>
    </td>
  );
}

export function ServicesScreen({ endpoints, owners, refresh }: {
  endpoints: Feed<ListenerSnapshot>;
  owners: Feed<ProcessSnapshot>;
  refresh: () => Promise<void>;
}) {
  const shown = endpoints.lastUsable;
  const listenerIssues = endpoints.latest?.issues ?? [];
  const freshOwners = owners.active && !owners.awaitingFresh && !owners.failure &&
    shown && endpoints.latest?.sampledAt === shown.sampledAt &&
    !endpoints.failure && !endpoints.awaitingFresh ? owners.latest : null;
  const attribution = new Map(freshOwners?.processes.map((process) => [process.id, process]));
  const processIssues = owners.latest?.issues ?? [];
  const processStatus = !owners.active ? 'Process attribution paused'
    : owners.failure?.message ?? (owners.awaitingFresh || !owners.latest ? 'Sampling processes'
      : processIssues.length > 0 ? 'Process scan has gaps' : 'Process scan complete');
  const rows = shown?.listeners ?? [];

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
          <p className="muted">Refresh pauses when DevOS loses focus. Process matches are limited to accessible processes for your user.</p>
          {listenerIssues.map(({ source, code, affectedCount }) =>
            <p key={`${source}:${code}`}>{tableName[source]} · {issueText[code]} ({affectedCount})</p>,
          )}
          {processIssues.map(({ source, code, affectedCount }) =>
            <p key={`${source}:${code}`}>Process scan · {issueText[code]} ({affectedCount})</p>,
          )}
        </div>

        <div className="services-table-scroll" role="region" aria-label="Listening sockets" tabIndex={0}>
          <table className="services-table">
            <colgroup><col /><col /><col /><col /><col /></colgroup>
            <thead><tr>
              <th scope="col">Protocol</th>
              <th scope="col">Address</th>
              <th scope="col">Port</th>
              <th scope="col">Socket UID</th>
              <th scope="col">Process</th>
            </tr></thead>
            <tbody>
              {rows.map((row) => (
                <tr key={row.id}>
                  <td>{row.protocol.toUpperCase()}<small className="muted">{row.protocol === 'tcp' ? 'Listening' : 'Bound'}</small></td>
                  <td>
                    <span className="socket-address">{row.localAddress}</span>
                    <small className="muted">{row.isWildcard
                      ? `All ${row.addressFamily === 'ipv4' ? 'IPv4' : 'IPv6'} interfaces`
                      : row.addressFamily === 'ipv4' ? 'IPv4' : 'IPv6'}</small>
                  </td>
                  <td className="socket-address">{row.localPort}</td>
                  <td>
                    {row.ownerUid ?? 'Unknown'}
                    {row.ownerIssue && <small className="muted">{issueText[row.ownerIssue]}</small>}
                  </td>
                  <ProcessCell listener={row} process={attribution.get(row.id)} sampled={Boolean(freshOwners)} />
                </tr>
              ))}
              {rows.length === 0 && (
                <tr><td colSpan={5} className="services-empty muted">
                  {shown?.tables.every(({ status }) => status === 'complete')
                    ? 'No listening ports in the last sample'
                    : 'No verified sockets to display'}
                </td></tr>
              )}
            </tbody>
          </table>
        </div>
      </section>
    </>
  );
}

export function ServicesPage() {
  return <ServicesScreen {...useListenerMonitor()} />;
}
