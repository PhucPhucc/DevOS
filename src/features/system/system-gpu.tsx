import { useId, useMemo, useRef } from 'react';
import type { GpuDevice, GpuIssue } from '../../ipc/system';
import { StatusIndicator } from '../../components/ui/status-indicator';
import type { GpuDeviceView, GpuField } from './gpu-readings';
import { formatBytes, HistoryChart, STALE_AFTER_MS, UsageBar } from './system-display';
import { IntelGpuSetup } from './system-gpu-setup';
import type { HistoryPoint, MonitorData } from './system-monitor';

const vendorLabels: Record<GpuDevice['vendor'], string> = {
  amd: 'AMD', intel: 'Intel', nvidia: 'NVIDIA', other: 'Other',
};
const issueLabels: Record<GpuIssue, string> = {
  unsupported: 'Unsupported',
  sampling: 'Collecting baseline…',
  missingTool: 'nvidia-smi unavailable',
  driverUnavailable: 'Driver unavailable',
  sleeping: 'Sleeping',
  permissionDenied: 'Permission denied',
  readFailed: 'Read failed',
  malformedData: 'Invalid driver reading',
  limitReached: 'Read limit reached',
  timeout: 'Timed out',
};

function gpuSampleIsStale(data: MonitorData) {
  const { gpu } = data;
  const age = gpu.snapshot && data.now - Date.parse(gpu.snapshot.sampledAt) > STALE_AFTER_MS;
  return Boolean(!gpu.snapshot || !data.active || data.failure || gpu.awaitingFresh || gpu.failure || gpu.snapshot?.issue || age);
}

function currentIntelAccessIssue(device: GpuDevice, stale: boolean) {
  if (!stale && device.vendor === 'intel' && device.driver === 'i915' && device.utilizationPercent.issue !== 'sleeping') {
    return device.intelCounterAccess;
  }
}

export function hasIntelSetupIssue(data: MonitorData) {
  const stale = gpuSampleIsStale(data);
  return data.gpu.devices.some(({ device }) => currentIntelAccessIssue(device, stale) !== undefined);
}

export function GpuPanel({ data }: { data: MonitorData }) {
  const { gpu } = data;
  const paused = !data.active;
  const stale = gpuSampleIsStale(data);
  const message = gpu.failure ?? data.failure?.message
    ?? (gpu.snapshot?.issue ? issueLabels[gpu.snapshot.issue] : null)
    ?? (paused ? 'GPU sampling paused.' : gpu.awaitingFresh ? 'Waiting for a GPU sample…' : undefined);

  if (gpu.devices.length === 0) {
    return <section className="panel gpu-panel" aria-label="Graphics processors">
      <h2>Graphics processors</h2>
      <p role="status" className="muted">{message ?? 'No GPUs detected.'}</p>
    </section>;
  }

  return <section className="gpu-workbench" aria-label="Graphics processors">
    <div className="gpu-devices">
      {gpu.devices.map((view) => <GpuDeviceCard key={view.device.id} view={view} samples={gpu.history} stale={stale} />)}
    </div>
    <div className="gpu-feedback">
      {message && <span role="status">{message}</span>}
      {gpu.snapshot?.truncated && <span>GPU discovery limit reached</span>}
      {gpu.snapshot && !stale && <time className="tabular" dateTime={gpu.snapshot.sampledAt}>GPU sample {displayTime(gpu.snapshot.sampledAt)}</time>}
    </div>
  </section>;
}

function GpuDeviceCard({ view, samples, stale }: {
  view: GpuDeviceView; samples: MonitorData['gpu']['history']; stale: boolean;
}) {
  const headingId = useId();
  const heading = useRef<HTMLHeadingElement>(null);
  const { device } = view;
  const history = useMemo<HistoryPoint[]>(() => samples.map((point) => {
    const sample = point.devices.find(({ id }) => id === device.id);
    const used = sample?.memoryUsedBytes.value;
    const total = sample?.memoryTotalBytes.value;
    return {
      sampledAt: point.sampledAt,
      gapBefore: point.gapBefore,
      cpuPercent: sample?.utilizationPercent.value ?? null,
      memoryPercent: used != null && total != null && total > 0 && used <= total ? used * 100 / total : null,
    };
  }), [samples, device.id]);
  const idle = device.utilizationPercent.issue === 'sleeping';
  const sharedMemory = device.memoryKind === 'shared';
  const vram = device.memoryKind === 'dedicated' || device.vendor === 'amd' || device.vendor === 'nvidia';
  const engines = device.engines ?? [];
  const showLoadByEngine = engines.length > 0 && device.utilizationPercent.value === null && !view.verified.utilizationPercent;
  const available = device.utilizationPercent.value !== null || device.memoryUsedBytes.value !== null
    || device.memoryTotalBytes.value !== null || device.temperatureCelsius.value !== null
    || device.powerWatts.value !== null || device.clockMhz?.value != null
    || device.engines?.some(({ utilizationPercent }) => utilizationPercent.value !== null);
  const hasVerified = Object.keys(view.verified).length > 0 || Object.values(view.verifiedEngines).some(Boolean);
  const readingStatus = stale && hasVerified ? 'Stale' : idle ? 'Sleeping' : available ? 'Live' : 'Unavailable';
  const hasLoadHistory = history.some(({ cpuPercent }) => cpuPercent !== null);
  const hasMemoryHistory = !sharedMemory && history.some(({ memoryPercent }) => memoryPercent !== null);
  const setupIssue = currentIntelAccessIssue(device, stale);

  return (
    <section className="panel gpu-panel" aria-labelledby={headingId}>
      <div className="gpu-card-heading">
        <div>
          <h2 id={headingId} ref={heading} tabIndex={-1}>{device.name}</h2>
          <p className="muted gpu-meta">{vendorLabels[device.vendor]}{device.driver && ` · ${device.driver}`}</p>
        </div>
        <StatusIndicator label={readingStatus} tone={readingStatus === 'Live' ? 'success' : readingStatus === 'Stale' ? 'warning' : 'neutral'} />
      </div>
      <dl className="gpu-readings tabular">
        <div><dt>Utilization</dt>
          {showLoadByEngine ? <dd className="gpu-value-note">By engine</dd> : <GpuValue view={view} field="utilizationPercent" format={percent} stale={stale} />}
        </div>
        <div><dt>{vram ? 'VRAM' : 'GPU memory'}</dt>
          {sharedMemory ? <dd className="gpu-value-note">Shared system memory</dd> : <>
            <GpuValue view={view} field="memoryUsedBytes" format={(value) => `${formatBytes(value)} used`} stale={stale} />
            <GpuValue view={view} field="memoryTotalBytes" format={(value) => `${formatBytes(value)} total`} stale={stale} secondary />
          </>}
        </div>
        <div><dt>Temperature</dt><GpuValue view={view} field="temperatureCelsius" format={(value) => `${value.toFixed(1)} °C`} stale={stale} unsupportedLabel={device.vendor === 'intel' ? 'No GPU sensor' : undefined} /></div>
        <div><dt>Power</dt><GpuValue view={view} field="powerWatts" format={(value) => `${value.toFixed(1)} W`} stale={stale} /></div>
      </dl>
      <div className="gpu-device-details">
        {device.clockMhz && <dl className="gpu-clock tabular">
          <dt>Clock</dt><GpuValue view={view} field="clockMhz" format={(value) => `${value.toFixed(0)} MHz`} stale={stale} />
        </dl>}
        {setupIssue && <IntelGpuSetup issue={setupIssue} focusTarget={heading} />}
        {engines.length > 0 && <section className="gpu-card-section">
          <h3>Engine utilization</h3>
          <dl className="gpu-engine-list tabular">
            {engines.map(({ id, label, utilizationPercent }) => (
              <div key={id}><dt>{label}</dt><ReadingValue reading={utilizationPercent}
                last={view.verifiedEngines[id]} format={percent} stale={stale} showBar /></div>
            ))}
          </dl>
        </section>}
        {(hasLoadHistory || hasMemoryHistory) && <div className="gpu-history">
          {hasLoadHistory && <GpuHistory title="GPU utilization" deviceName={device.name} history={history} field="cpuPercent" />}
          {hasMemoryHistory && <GpuHistory title="GPU memory usage" deviceName={device.name} history={history} field="memoryPercent" />}
        </div>}
      </div>
    </section>
  );
}

function displayTime(sampledAt: string) {
  return sampledAt.slice(11, 19) + ' UTC';
}

const percent = (value: number) => `${value.toFixed(1)}%`;

function GpuValue({ view, field, ...props }: {
  view: GpuDeviceView; field: GpuField; format: (value: number) => string; stale: boolean; secondary?: boolean; unsupportedLabel?: string;
}) {
  const reading = view.device[field];
  return reading ? <ReadingValue reading={reading} last={view.verified[field]} {...props} /> : null;
}

function ReadingValue({ reading: current, last, format, stale, secondary = false, unsupportedLabel, showBar = false }: {
  reading: GpuDevice['powerWatts']; last?: { value: number; sampledAt: string };
  format: (value: number) => string; stale: boolean; secondary?: boolean; unsupportedLabel?: string;
  showBar?: boolean;
}) {
  if (current.value === null && !last) {
    return <dd className="gpu-value-note muted">
      {current.issue === 'unsupported' && unsupportedLabel ? unsupportedLabel : issueLabels[current.issue]}{secondary && ' (total)'}
    </dd>;
  }
  const old = Boolean(last && (stale || current.value === null));
  const value = current.value ?? last?.value;
  return (
    <dd className={secondary ? 'gpu-value-note muted' : 'gpu-value'}>
      {showBar && value !== undefined && <UsageBar percent={value} stale={old} />}
      {value !== undefined && (showBar ? <span>{format(value)}</span> : format(value))}
      {old && last && <small className="gpu-value-note muted">
        Stale · <time dateTime={last.sampledAt}>{displayTime(last.sampledAt)}</time>
        {current.issue && ` · ${issueLabels[current.issue]}`}
      </small>}
    </dd>
  );
}

function GpuHistory({ title, deviceName, history, field }: {
  title: string; deviceName: string; history: HistoryPoint[]; field: 'cpuPercent' | 'memoryPercent';
}) {
  return <section className="gpu-card-section gpu-chart-panel">
    <h3>{title} history</h3>
    <HistoryChart history={history} field={field} label={`${title} for ${deviceName}, 0 to 100 percent.`} timeAxis />
  </section>;
}
