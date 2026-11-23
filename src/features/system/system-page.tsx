import { Activity, MemoryStick, RefreshCw } from 'lucide-react';
import { memo, type ReactNode } from 'react';
import type { SystemIssueCode } from '../../ipc/system';
import type { HistoryPoint, MonitorData } from './system-monitor';
import { useSystemMonitor } from './system-provider';

const STALE_AFTER_MS = 12_000;
const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
const issueText: Record<SystemIssueCode, string> = {
  SOURCE_MISSING: 'Kernel data is missing.',
  PERMISSION_DENIED: 'Permission denied.',
  READ_FAILED: 'Kernel data could not be read.',
  MALFORMED_DATA: 'Kernel data could not be parsed.',
  COUNTERS_RESET: 'CPU counters reset.',
  NO_CPU_DELTA: 'CPU counters did not advance.',
  LIMIT_REACHED: 'Kernel data exceeded the read limit.',
};

function formatBytes(bytes: number) {
  let unit = 0;
  while (bytes >= 1_024 && unit < units.length - 1) {
    bytes /= 1_024;
    unit++;
  }
  return `${unit === 0 ? bytes : bytes.toFixed(1)} ${units[unit]}`;
}

function feedback(data: MonitorData, metric: 'cpu' | 'memory') {
  const last = data[metric];
  const latest = data.snapshot?.[metric];
  const sampledAt = last?.sampledAt ?? data.snapshot?.sampledAt;
  const aged = last && data.now - Date.parse(last.sampledAt) > STALE_AFTER_MS;
  const stale = Boolean(last && (
    !data.active || data.awaitingFresh || data.failure || latest?.status !== 'ready' || aged
  ));

  let status = 'Current sample';
  if (!data.active) status = 'Paused';
  else if (data.failure) status = data.failure.message;
  else if (latest?.issue) status = issueText[latest.issue.code];
  else if (metric === 'cpu' && latest?.status === 'initializing') status = 'Sampling CPU';
  else if (data.awaitingFresh || !latest || aged) status = 'Waiting for a fresh sample';

  return { status, stale, sampledAt };
}

const HistoryChart = memo(function HistoryChart({
  history, field, label,
}: {
  history: HistoryPoint[];
  field: 'cpuPercent' | 'memoryPercent';
  label: string;
}) {
  let connected = false;
  const points: { x: number; y: number; startsSegment: boolean }[] = [];
  for (const [index, point] of history.entries()) {
    const percent = point[field];
    if (percent === null) {
      connected = false;
      continue;
    }
    points.push({
      x: 60 - history.length + index,
      y: 23 - percent * 0.22,
      startsSegment: !connected || point.gapBefore,
    });
    connected = true;
  }
  const line = points.map(({ x, y, startsSegment }) =>
    `${startsSegment ? 'M' : 'L'}${x},${y.toFixed(2)}`,
  ).join(' ');

  return (
    <div className="metric-chart">
      <span className="metric-chart-label muted">Recent samples</span>
      <svg role="img" aria-label={label} viewBox="-1 0 61 24" preserveAspectRatio="none">
        <path className="metric-chart-grid" d="M-1,1H60 M-1,12H60 M-1,23H60" />
        <path className="metric-chart-line" d={line} />
        {points.map(({ x, y, startsSegment }, index) =>
          startsSegment && points[index + 1]?.startsSegment !== false ? (
            <path className="metric-chart-line" key={x} d={`M${x - 0.3},${y}h0.6`} />
          ) : null,
        )}
      </svg>
    </div>
  );
});

function MetricCard({
  title, icon, value, detail, status, stale, sampledAt, children,
}: {
  title: string;
  icon: ReactNode;
  value: string;
  detail: string;
  status: string;
  stale: boolean;
  sampledAt?: string;
  children: ReactNode;
}) {
  return (
    <section className="panel metric-card" aria-label={title}>
      <h2>{icon}{title}</h2>
      <p className="metric-value">{value}</p>
      <p className="metric-detail muted">{detail}</p>
      {children}
      <div className="metric-footer">
        <p role="status" className="metric-status" data-stale={stale}>
          {stale ? `Stale · ${status}` : status}
        </p>
        <p className="metric-time muted">
          {sampledAt ? <time dateTime={sampledAt}>{sampledAt.slice(0, 19).replace('T', ' ')} UTC</time> : 'No sample yet'}
        </p>
      </div>
    </section>
  );
}

export function SystemPage() {
  const { data, refresh } = useSystemMonitor();
  return <SystemScreen data={data} refresh={refresh} />;
}

export function SystemScreen({ data, refresh }: { data: MonitorData; refresh: () => Promise<void> }) {
  const cpu = data.cpu?.reading;
  const memory = data.memory?.reading;

  return (
    <>
      <div className="page-heading">
        <div>
          <h1 tabIndex={-1}>System</h1>
          <p className="muted">Samples every 2 seconds when focused and every 5 seconds when unfocused.</p>
        </div>
        <button
          type="button" className="button secondary-button"
          aria-busy={data.fetching} aria-disabled={!data.active}
          onClick={() => void refresh()}
        >
          <RefreshCw size={15} aria-hidden="true" />Refresh
        </button>
      </div>
      <div className="system-grid">
        <MetricCard
          title="CPU" icon={<Activity size={18} aria-hidden="true" />}
          value={cpu ? `${cpu.usagePercent.toFixed(1)}%` : 'Unknown'}
          detail={cpu ? `Across all CPUs · ${(cpu.intervalMs / 1_000).toFixed(1)} s sample` : 'Across all CPUs'}
          {...feedback(data, 'cpu')}
        >
          <HistoryChart history={data.history} field="cpuPercent" label="Recent CPU utilization, 0 to 100 percent." />
        </MetricCard>
        <MetricCard
          title="RAM" icon={<MemoryStick size={18} aria-hidden="true" />}
          value={memory ? formatBytes(memory.usedBytes) : 'Unknown'}
          detail={memory ? `${formatBytes(memory.availableBytes)} available · ${formatBytes(memory.totalBytes)} total` : 'Used memory'}
          {...feedback(data, 'memory')}
        >
          <HistoryChart history={data.history} field="memoryPercent" label="Recent RAM used, 0 to 100 percent." />
        </MetricCard>
      </div>
    </>
  );
}
