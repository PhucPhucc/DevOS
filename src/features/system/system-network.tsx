import { ArrowDown, ArrowUp } from 'lucide-react';
import { memo, useId, useState } from 'react';
import type { NetworkInterface } from '../../ipc/system';
import { StatusIndicator } from '../../components/ui/status-indicator';
import { formatBytes, formatRate, formatSubsystemIssue, resolveSubsystem, SampleFeedback, STALE_AFTER_MS } from './system-display';
import type { HistoryPoint, MonitorData } from './system-monitor';

const linkLabels: Record<NetworkInterface['linkState'], string> = {
  up: 'Up', down: 'Down', lowerLayerDown: 'Lower layer down', dormant: 'Dormant',
  testing: 'Testing', notPresent: 'Not present', unknown: 'Unknown',
};

const bytes = (value: number | null | undefined) => value == null ? 'Unknown' : formatBytes(value);
const rate = (value: number | null | undefined) => value == null ? 'Unknown' : formatRate(value);

export function NetworkPanel({ data }: { data: MonitorData }) {
  const [selected, setSelected] = useState('');
  const chartId = useId();
  const tableId = useId();
  const aggregate = resolveSubsystem(data, 'network');
  const rates = aggregate.last?.reading;
  const counters = aggregate.stale && rates ? rates : aggregate.latest;
  const inventory = data.snapshot?.network.interfaces != null
    ? { reading: data.snapshot.network.interfaces, sampledAt: data.snapshot.sampledAt }
    : data.networkInterfaces;
  const rows = inventory?.reading ?? [];
  const inventoryStale = Boolean(inventory && (!data.active || data.awaitingFresh || data.failure
    || data.snapshot?.network.interfaces == null || data.now - Date.parse(inventory.sampledAt) > STALE_AFTER_MS));
  const picked = rows.find(({ id }) => id === selected);

  return (
    <div className="network-panel">
      <section className="panel network-summary" aria-label="Network totals">
        <div className="network-section-heading">
          <h2>Throughput</h2>
          <StatusIndicator label={aggregate.badgeLabel} tone={aggregate.badgeTone} />
        </div>
        <dl className="network-totals tabular">
          <div data-direction="rx"><dt><ArrowDown size={14} aria-hidden="true" />Download (RX)</dt><dd>{rate(rates?.rxBytesPerSec)}</dd>
            <dd className="network-counter muted">{bytes(counters?.totalRxBytes)} total received</dd></div>
          <div data-direction="tx"><dt><ArrowUp size={14} aria-hidden="true" />Upload (TX)</dt><dd>{rate(rates?.txBytesPerSec)}</dd>
            <dd className="network-counter muted">{bytes(counters?.totalTxBytes)} total sent</dd></div>
        </dl>
        <SampleFeedback status={aggregate.status} stale={aggregate.stale} sampledAt={aggregate.sampledAt} />
      </section>

      <section className="panel network-history" aria-labelledby={chartId}>
        <div className="network-section-heading">
          <h2 id={chartId}>Traffic history</h2>
          <label className="network-picker">Interface
            <select className="button secondary-button" value={picked?.id ?? ''} onChange={(event) => setSelected(event.currentTarget.value)}>
              <option value="">Aggregate</option>
              {rows.map(({ id, name }) => <option key={id} value={id}>{name}</option>)}
            </select>
          </label>
        </div>
        <NetworkChart history={data.history} selectedId={picked?.id} label={picked?.name ?? 'Aggregate'} />
      </section>

      <section className="panel network-interfaces" aria-labelledby={tableId}>
        <div className="network-section-heading">
          <h2 id={tableId}>Interfaces</h2>
          {inventoryStale && <StatusIndicator label="Stale" tone="warning" />}
        </div>
        {rows.length === 0 ? (
          <p className="muted">{inventory && !inventoryStale
            ? 'No eligible non-loopback interfaces.'
            : aggregate.status ?? 'No interface data yet.'}</p>
        ) : (
          <div role="region" className="network-table-region" aria-labelledby={tableId} tabIndex={0}>
            <table className="network-table tabular" aria-label="Network interface readings">
              <thead><tr>
                <th scope="col">Interface</th><th scope="col">Link</th><th scope="col">In total</th>
                <th scope="col">RX rate</th><th scope="col">TX rate</th>
                <th scope="col">Total RX</th><th scope="col">Total TX</th>
              </tr></thead>
              <tbody>{rows.map((row) => (
                <tr key={row.id} data-network-interface={row.name}>
                  <th scope="row" title={row.name}>{row.name}</th>
                  <td>{linkLabels[row.linkState]}</td>
                  <td>{row.includedInTotal ? 'Yes' : 'No'}</td>
                  <td>{interfaceRate(row, row.rxBytesPerSec)}</td>
                  <td>{interfaceRate(row, row.txBytesPerSec)}</td>
                  <td>{bytes(row.totalRxBytes)}</td><td>{bytes(row.totalTxBytes)}</td>
                </tr>
              ))}</tbody>
            </table>
          </div>
        )}
        {inventory && <p className="network-sample muted">
          <span>{rows.length} {rows.length === 1 ? 'interface' : 'interfaces'}</span>
          <NetworkTime sampledAt={inventory.sampledAt} />
        </p>}
      </section>
    </div>
  );
}

function interfaceRate(row: NetworkInterface, value: number | null) {
  if (value !== null) return formatRate(value);
  const reason = row.issue ? formatSubsystemIssue('network', row.issue) : undefined;
  return <span className="muted" title={reason}>{row.status === 'initializing' ? 'Sampling' : 'Unknown'}</span>;
}

function NetworkTime({ sampledAt }: { sampledAt?: string }) {
  return sampledAt
    ? <time dateTime={sampledAt} className="tabular">{sampledAt.slice(0, 19).replace('T', ' ')} UTC</time>
    : <span>No sample yet</span>;
}

const chartWidth = 600;
const chartHeight = 120;
const chartInset = 2;

function chartSeries(history: HistoryPoint[], selectedId?: string) {
  const points = history.map(({ sampledAt, network, gapBefore }) => ({
    time: sampledAt ? Date.parse(sampledAt) : NaN,
    values: selectedId ? network?.interfaces[selectedId] : network?.total,
    members: network?.members,
    gap: gapBefore,
  }));
  const times = points.map(({ time }) => time).filter(Number.isFinite);
  const earliest = Math.min(...times);
  const latest = Math.max(...times);
  const span = Math.max(1, latest - earliest);
  const peak = Math.max(1, ...points.flatMap(({ values }) => values ?? []));
  const ceiling = Math.max(2, 2 ** Math.ceil(Math.log2(peak)));
  let rx = '';
  let tx = '';
  for (const [index, point] of points.entries()) {
    if (!point.values || !Number.isFinite(point.time)) continue;
    const previous = points[index - 1];
    const next = points[index + 1];
    const move = point.gap || !previous?.values || !Number.isFinite(previous.time)
      || previous.time >= point.time || (!selectedId && previous.members !== point.members);
    const single = move && (!next?.values || next.gap || !Number.isFinite(next.time)
      || next.time <= point.time || (!selectedId && next.members !== point.members));
    const x = chartInset + (chartWidth - 2 * chartInset) * (point.time - earliest) / span;
    const command = (value: number) => {
      const y = chartHeight - chartInset - (chartHeight - 2 * chartInset) * value / ceiling;
      return (move ? 'M' : 'L') + x.toFixed(2) + ',' + y.toFixed(2) + (single ? 'h0.5 ' : ' ');
    };
    rx += command(point.values[0]);
    tx += command(point.values[1]);
  }
  return { rx: rx.trim(), tx: tx.trim(), ceiling, earliest, latest };
}

function timeLabel(time: number) {
  return new Date(time).toISOString().slice(11, 19);
}

export const NetworkOverviewTrend = memo(function NetworkOverviewTrend({ history }: { history: HistoryPoint[] }) {
  const { rx, tx } = chartSeries(history);
  return <figure className="network-overview-trend">
    <figcaption className="muted">Recent traffic</figcaption>
    <div className="network-plot">
      <NetworkPlot label="Aggregate" rx={rx} tx={tx} />
      {!(rx || tx) && <p className="network-empty-chart muted">Waiting for a measured rate</p>}
    </div>
  </figure>;
});

function NetworkPlot({ label, rx, tx }: { label: string; rx: string; tx: string }) {
  return <svg role="img" aria-label={`${label} download and upload over time`}
    viewBox={`0 0 ${chartWidth} ${chartHeight}`} preserveAspectRatio="none">
    <path className="metric-chart-grid" d="M0,2H600 M0,60H600 M0,118H600" />
    <path className="network-rx" d={rx} />
    <path className="network-tx" d={tx} />
  </svg>;
}

const NetworkChart = memo(function NetworkChart({ history, selectedId, label }: {
  history: HistoryPoint[]; selectedId?: string; label: string;
}) {
  const { rx, tx, ceiling, earliest, latest } = chartSeries(history, selectedId);
  const hasRates = Boolean(rx || tx);
  return (
    <>
      <ul className="network-legend muted" aria-label="History legend">
        <li data-series="rx">Download (RX)</li><li data-series="tx">Upload (TX)</li>
      </ul>
      <figure className="network-chart">
        <div className="network-axis muted tabular" aria-hidden="true">
          <span>{hasRates && formatRate(ceiling)}</span>
          <span>{hasRates && formatRate(ceiling / 2)}</span>
          <span>{hasRates && '0 B/s'}</span>
        </div>
        <div className="network-plot">
          <NetworkPlot label={label} rx={rx} tx={tx} />
          {!hasRates && <p className="network-empty-chart muted">Waiting for a measured rate</p>}
        </div>
        <figcaption className="network-time-axis muted tabular">
          {hasRates && <><span>{timeLabel(earliest)}</span><span>{timeLabel(latest)} UTC</span></>}
        </figcaption>
      </figure>
    </>
  );
});
