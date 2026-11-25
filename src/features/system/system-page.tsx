import { Activity, MemoryStick } from 'lucide-react';
import { ToolbarSlot, useWorkbenchAttention } from '../../app/toolbar-context';
import { samplingLabels } from '../../app/status-bar';
import { RefreshButton } from '../../components/ui/refresh-button';
import { StatusIndicator } from '../../components/ui/status-indicator';
import type { ReactNode } from 'react';
import { formatBytes, HistoryChart, metricFeedback, resolveSubsystem } from './system-display';
import type { MonitorData } from './system-monitor';
import { useSystemMonitor } from './system-provider';
import { NetworkCard, StorageDiskCard, SwapLoadCard, ThermalsCard } from './system-subsystems';

function MetricSummary({ title, icon, value, total, detail, stale, sampledAt }: {
  title: string;
  icon: ReactNode;
  value: string;
  total?: string;
  detail: string;
  stale: boolean;
  sampledAt?: string;
}) {
  const unknown = value === 'Unknown';
  return (
    <section className="metric-summary" aria-label={title}>
      <div className="metric-summary-heading">
        <h2>{icon}{title}</h2>
        <StatusIndicator label={unknown ? 'Unknown reading' : stale ? 'Stale' : 'Live'}
          tone={unknown ? 'neutral' : stale ? 'warning' : 'success'} />
      </div>
      <p className="metric-value">{value}{total && <span className="metric-total muted"> / {total}</span>}</p>
      <div className="metric-meta tabular">
        <span className="metric-detail muted" title={detail}>{detail}</span>
        {sampledAt
          ? <time className="metric-time muted" dateTime={sampledAt}>{sampledAt.slice(0, 19).replace('T', ' ')} UTC</time>
          : <span className="metric-time muted">No sample yet</span>}
      </div>
    </section>
  );
}

function MetricChartPane({ title, status, stale, children }: {
  title: string;
  status: string;
  stale: boolean;
  children: ReactNode;
}) {
  const message = stale ? 'Stale · ' + status : status;
  return (
    <section className="metric-card" aria-label={title + ' history'}>
      <h2>{title} history</h2>
      {children}
      <p role="status" className="metric-status" data-stale={stale} title={message}>{message}</p>
    </section>
  );
}

export function SystemPage() {
  const { data, refresh } = useSystemMonitor();
  const attention = useWorkbenchAttention();
  return <SystemScreen data={data} refresh={refresh} cadence={samplingLabels[attention]} />;
}

export function SystemScreen({ data, refresh, cadence }: {
  data: MonitorData;
  refresh: () => Promise<void>;
  cadence?: string;
}) {
  const cpu = data.cpu?.reading;
  const memory = data.memory?.reading;
  const cpuFeedback = metricFeedback(data, 'cpu');
  const memoryFeedback = metricFeedback(data, 'memory');
  const swap = resolveSubsystem(data, 'swap');
  const loadAverage = resolveSubsystem(data, 'loadAverage');
  const storage = resolveSubsystem(data, 'storage');
  const diskIo = resolveSubsystem(data, 'diskIo');
  const network = resolveSubsystem(data, 'network');
  const thermals = resolveSubsystem(data, 'thermals');

  return (
    <>
      <ToolbarSlot title="System" badge={data.active ? cadence : samplingLabels.hidden}>
        <RefreshButton aria-disabled={!data.active || data.fetching} onRefresh={refresh} />
      </ToolbarSlot>
      <div className="telemetry-workbench">
        <div className="system-kpis">
          <MetricSummary title="CPU" icon={<Activity size={15} aria-hidden="true" />}
            value={cpu ? cpu.usagePercent.toFixed(1) + '%' : 'Unknown'}
            detail={cpu ? 'Across all CPUs · ' + (cpu.intervalMs / 1_000).toFixed(1) + ' s sample' : 'Across all CPUs'}
            {...cpuFeedback} />
          <MetricSummary title="RAM" icon={<MemoryStick size={15} aria-hidden="true" />}
            value={memory ? formatBytes(memory.usedBytes) : 'Unknown'} total={memory && formatBytes(memory.totalBytes)}
            detail={memory ? formatBytes(memory.availableBytes) + ' available' : 'Used memory'} {...memoryFeedback} />
        </div>
        <div className="system-charts">
          <MetricChartPane title="CPU" {...cpuFeedback}>
            <HistoryChart history={data.history} field="cpuPercent" label="Recent CPU utilization, 0 to 100 percent." />
          </MetricChartPane>
          <MetricChartPane title="RAM" {...memoryFeedback}>
            <HistoryChart history={data.history} field="memoryPercent" label="Recent RAM used, 0 to 100 percent." />
          </MetricChartPane>
        </div>
        <div className="system-subsystems">
          <SwapLoadCard swap={swap} loadAverage={loadAverage} />
          <StorageDiskCard storage={storage} diskIo={diskIo} />
          <NetworkCard network={network} />
          <ThermalsCard thermals={thermals} />
        </div>
      </div>
    </>
  );
}
