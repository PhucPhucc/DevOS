import { Activity, ArrowDownUp, Cpu, Gpu, HardDrive, LayoutDashboard, ListTree, MemoryStick } from 'lucide-react';
import { useCallback, useEffect, useRef, useState, type KeyboardEvent, type ReactNode } from 'react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { RefreshButton } from '../../components/ui/refresh-button';
import { StatusIndicator } from '../../components/ui/status-indicator';
import { formatBytes, HistoryChart, metricFeedback, resolveSubsystem, SampleFeedback } from './system-display';
import { GpuPanel, hasIntelSetupIssue } from './system-gpu';
import { NetworkPanel } from './system-network';
import { ProcessesPanel } from './system-processes';
import type { MonitorData } from './system-monitor';
import { useSystemMonitor } from './system-provider';
import { NetworkCard, StorageDiskCard, SwapLoadCard, ThermalsCard } from './system-subsystems';

type MetricFeedback = ReturnType<typeof metricFeedback>;

function MetricSummary({ title, icon, value, total, detail, feedback, children }: {
  title: string;
  icon: ReactNode;
  value: string;
  total?: string;
  detail: string;
  feedback: MetricFeedback;
  children?: ReactNode;
}) {
  return (
    <section className="metric-summary" aria-label={title}>
      <div className="metric-summary-heading">
        <h2>{icon}{title}</h2>
        <StatusIndicator label={feedback.badgeLabel} tone={feedback.badgeTone} />
      </div>
      <p className="metric-value">{value}{total && <span className="metric-total muted"> / {total}</span>}</p>
      <p className="metric-detail muted tabular">{detail}</p>
      {children}
    </section>
  );
}

function MetricChartPane({ title, feedback, children }: {
  title: string;
  feedback: MetricFeedback;
  children: ReactNode;
}) {
  return (
    <section className="metric-card" aria-label={title + ' history'}>
      <h2>{title} history</h2>
      {children}
      <SampleFeedback {...feedback} />
    </section>
  );
}

export function SystemPage() {
  const { data, refresh, selectGpu, selectProcesses } = useSystemMonitor();
  useEffect(() => () => {
    selectGpu(false);
    selectProcesses(false);
  }, [selectGpu, selectProcesses]);
  return (
    <SystemScreen
      data={data}
      refresh={refresh}
      onGpuSelected={selectGpu}
      onProcessesSelected={selectProcesses}
    />
  );
}

const tabs = [
  { id: 'overview', label: 'Overview', icon: LayoutDashboard },
  { id: 'cpu-memory', label: 'CPU & Memory', icon: Cpu },
  { id: 'network', label: 'Network', icon: ArrowDownUp },
  { id: 'storage', label: 'Storage', icon: HardDrive },
  { id: 'gpu', label: 'GPU', icon: Gpu },
  { id: 'processes', label: 'Processes', icon: ListTree },
] as const;
export type SystemTab = (typeof tabs)[number]['id'];

export function applySystemTabSelection(
  id: SystemTab,
  callbacks?: {
    onGpuSelected?: (selected: boolean) => void;
    onProcessesSelected?: (selected: boolean) => void;
  },
): number {
  const index = Math.max(0, tabs.findIndex((item) => item.id === id));
  callbacks?.onGpuSelected?.(id === 'gpu');
  callbacks?.onProcessesSelected?.(id === 'processes');
  return index;
}

export function SystemScreen({
  data,
  refresh,
  cadence = data.cadence,
  onGpuSelected,
  onProcessesSelected,
  initialTab = 'overview',
}: {
  data: MonitorData;
  refresh: () => Promise<void>;
  cadence?: string;
  onGpuSelected?: (selected: boolean) => void;
  onProcessesSelected?: (selected: boolean) => void;
  initialTab?: SystemTab;
}) {
  const initialIndex = Math.max(0, tabs.findIndex((item) => item.id === initialTab));
  const [selected, setSelected] = useState(initialIndex);
  const [focused, setFocused] = useState(initialIndex);
  const buttons = useRef<Array<HTMLButtonElement | null>>([]);
  const selectTab = useCallback((id: SystemTab) => {
    const index = applySystemTabSelection(id, { onGpuSelected, onProcessesSelected });
    setSelected(index);
    setFocused(index);
  }, [onGpuSelected, onProcessesSelected]);
  const openDetails = useCallback((id: SystemTab) => {
    buttons.current[tabs.findIndex((item) => item.id === id)]?.focus();
    selectTab(id);
  }, [selectTab]);
  const openNetwork = useCallback(() => openDetails('network'), [openDetails]);
  const openStorage = useCallback(() => openDetails('storage'), [openDetails]);
  const tab = tabs[selected].id;
  const showCpuMemory = tab === 'overview' || tab === 'cpu-memory';
  const cpu = data.cpu?.reading;
  const memory = data.memory?.reading;
  const metrics = [
    {
      field: 'cpuPercent', chartLabel: 'Recent CPU utilization, 0 to 100 percent.',
      summary: {
        title: 'CPU', icon: <Activity size={15} aria-hidden="true" />,
        value: cpu ? cpu.usagePercent.toFixed(1) + '%' : 'Unknown',
        detail: cpu ? 'Across all CPUs · ' + (cpu.intervalMs / 1_000).toFixed(1) + ' s sample' : 'Across all CPUs',
        feedback: metricFeedback(data, 'cpu'),
      },
    },
    {
      field: 'memoryPercent', chartLabel: 'Recent RAM used, 0 to 100 percent.',
      summary: {
        title: 'RAM', icon: <MemoryStick size={15} aria-hidden="true" />,
        value: memory ? formatBytes(memory.usedBytes) : 'Unknown',
        total: memory && formatBytes(memory.totalBytes),
        detail: memory ? formatBytes(memory.availableBytes) + ' available' : 'Used memory',
        feedback: metricFeedback(data, 'memory'),
      },
    },
  ] as const;
  const swap = resolveSubsystem(data, 'swap');
  const loadAverage = resolveSubsystem(data, 'loadAverage');
  const storage = resolveSubsystem(data, 'storage');
  const diskIo = resolveSubsystem(data, 'diskIo');
  const network = resolveSubsystem(data, 'network');
  const thermals = resolveSubsystem(data, 'thermals');

  function onTabKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    const offsets: Record<string, number> = { ArrowLeft: -1, ArrowRight: 1 };
    const offset = offsets[event.key];
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? tabs.length - 1 :
      offset ? (focused + offset + tabs.length) % tabs.length : null;
    if (next === null) return;
    event.preventDefault();
    buttons.current[next]?.focus();
  }

  return (
    <>
      <ToolbarSlot title="System" badge={<>
        {data.active ? cadence : 'Paused'}
        {data.snapshot && <span title={data.snapshot.sampledAt}>
          {' · '}{data.failure || data.awaitingFresh || !data.active ? 'Stale' : 'Sampled'}
          {' '}<time dateTime={data.snapshot.sampledAt}>{data.snapshot.sampledAt.slice(11, 19)} UTC</time>
        </span>}
      </>}>
        <RefreshButton label={tab === 'gpu' && hasIntelSetupIssue(data) ? 'Check again' : 'Refresh'}
          aria-disabled={!data.active || data.fetching} onRefresh={refresh} />
      </ToolbarSlot>
      <div className="telemetry-workbench">
        <div className="system-tabs" role="tablist" aria-label="System metrics"
          onKeyDown={onTabKeyDown} onBlur={(event) => {
            if (!event.currentTarget.contains(event.relatedTarget)) setFocused(selected);
          }}>
          {tabs.map(({ id, label, icon: Icon }, index) => (
            <button key={id} id={`system-tab-${id}`} type="button" role="tab"
              className="system-tab" aria-selected={index === selected}
              aria-controls={`system-panel-${id}`} tabIndex={index === focused ? 0 : -1}
              ref={(button) => { buttons.current[index] = button; }}
              onFocus={() => setFocused(index)}
              onClick={() => selectTab(id)}><Icon size={15} aria-hidden="true" />{label}</button>
          ))}
        </div>
        {tabs.map(({ id }) => (
          <div key={id} id={`system-panel-${id}`} className="system-tab-panel" data-system-tab={id}
            role="tabpanel" aria-labelledby={`system-tab-${id}`}
            tabIndex={id === tab ? 0 : undefined} hidden={id !== tab}>
            {id === tab && (
              id === 'processes' ? (
                <ProcessesPanel data={data} onRefresh={refresh} />
              ) : (
                <div className="system-panel-body">
                  {tab === 'overview' && (
                    <div className="system-overview-metrics">
                      {metrics.map(({ field, chartLabel, summary }) => (
                        <MetricSummary key={field} {...summary}>
                          <HistoryChart history={data.history} field={field} label={chartLabel} />
                          <SampleFeedback {...summary.feedback} />
                        </MetricSummary>
                      ))}
                    </div>
                  )}
                  {tab === 'cpu-memory' && <>
                    <div className="system-kpis">
                      {metrics.map(({ field, summary }) => (
                        <MetricSummary key={field} {...summary} />
                      ))}
                    </div>
                    <div className="system-charts">
                      {metrics.map(({ field, chartLabel, summary }) => (
                        <MetricChartPane key={field} title={summary.title} feedback={summary.feedback}>
                          <HistoryChart history={data.history} field={field} label={chartLabel} />
                        </MetricChartPane>
                      ))}
                    </div>
                  </>}
                  {tab === 'gpu' && <GpuPanel data={data} />}
                  {tab === 'network' && <NetworkPanel data={data} />}
                  {tab !== 'network' && tab !== 'gpu' && <div className="system-subsystems" data-system-view={tab}>
                    {tab === 'overview' && <NetworkCard network={network} history={data.history} onOpenDetails={openNetwork} />}
                    {(tab === 'overview' || tab === 'storage') && <StorageDiskCard storage={storage} diskIo={diskIo}
                      onOpenDetails={tab === 'overview' ? openStorage : undefined} />}
                    {showCpuMemory && <SwapLoadCard swap={swap} loadAverage={loadAverage} />}
                    {showCpuMemory && <ThermalsCard thermals={thermals} />}
                  </div>}
                </div>
              )
            )}
          </div>
        ))}
      </div>
    </>
  );
}
