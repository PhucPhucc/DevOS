import { memo } from 'react';
import type { SystemIssueCode, SystemSource } from '../../ipc/system';
import type { HistoryPoint, MonitorData } from './system-monitor';

export const STALE_AFTER_MS = 12_000;
const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
const issueText: Record<SystemIssueCode, string> = {
  SOURCE_MISSING: 'Kernel data is missing.',
  PERMISSION_DENIED: 'Permission denied.',
  READ_FAILED: 'Kernel data could not be read.',
  MALFORMED_DATA: 'Kernel data could not be parsed.',
  COUNTERS_RESET: 'CPU counters reset.',
  NO_CPU_DELTA: 'CPU counters did not advance.',
  NO_TIME_DELTA: 'Sample interval was too short to measure throughput.',
  LIMIT_REACHED: 'Kernel data exceeded the read limit.',
  UNSUPPORTED_FS: 'Unsupported network or virtual filesystem skipped.',
};

export function formatSubsystemIssue(
  source: SystemSource,
  code: SystemIssueCode,
  partial = false,
): string {
  if (code === 'SOURCE_MISSING') {
    switch (source) {
      case 'diskIo':
        return 'No whole block devices exposed.';
      case 'thermals':
        return 'No readable hardware thermal sensors exposed.';
      case 'swap':
        return 'Swap metrics are missing from kernel data.';
      case 'loadAverage':
        return 'Load average data is missing.';
      case 'storage':
        return 'Storage mount could not be found.';
      case 'network':
        return 'No active non-loopback network interfaces.';
      case 'processes':
        return 'Process table is missing from kernel data.';
      default:
        return issueText.SOURCE_MISSING;
    }
  }
  if (code === 'COUNTERS_RESET') {
    if (source === 'diskIo') return 'Disk I/O counters reset.';
    if (source === 'network') return 'Network counters reset.';
    if (source === 'processes') return 'Process CPU counters reset.';
  }
  if (code === 'UNSUPPORTED_FS' && source === 'storage' && partial) {
    return 'Home folder uses an unsupported network or virtual filesystem.';
  }
  return issueText[code];
}

export function formatBytes(bytes: number) {
  let value = bytes;
  let unit = 0;
  while (value >= 1_024 && unit < units.length - 1) {
    value /= 1_024;
    unit++;
  }
  return `${unit === 0 ? value : value.toFixed(1)} ${units[unit]}`;
}

export function formatRate(bytesPerSec: number) {
  return `${formatBytes(bytesPerSec)}/s`;
}

export function formatUsagePercent(usedBytes: number, totalBytes: number): number {
  if (totalBytes <= 0) return 0;
  return Math.min(100, Math.max(0, (100 * usedBytes) / totalBytes));
}

export function UsageBar({ percent, stale = false }: { percent: number; stale?: boolean }) {
  const clamped = Math.min(100, Math.max(0, percent));
  return (
    <svg className="subsystem-bar" viewBox="0 0 100 4" preserveAspectRatio="none"
      aria-hidden="true" data-stale={stale || undefined}>
      <rect className="subsystem-bar-track" width="100" height="4" />
      <rect className="subsystem-bar-fill" width={clamped.toFixed(1)} height="4" />
    </svg>
  );
}

export type SubsystemKey = 'swap' | 'loadAverage' | 'storage' | 'diskIo' | 'network' | 'thermals';

export type ResolvedSubsystem<K extends SubsystemKey> = {
  last: MonitorData[K];
  latest: NonNullable<MonitorData['snapshot']>[K] | undefined;
  sampledAt: string | undefined;
  stale: boolean;
  initializing: boolean;
  partialReason: string | null;
  status: string | null;
  badgeLabel: 'Live' | 'Stale' | 'Partial' | 'Sampling' | 'Unavailable' | 'Paused';
  badgeTone: 'success' | 'warning' | 'danger' | 'neutral';
};

const initializingStatus: Partial<Record<SubsystemKey, string>> = {
  diskIo: 'Sampling disk I/O',
  network: 'Sampling network',
};

export function resolveSubsystem<K extends SubsystemKey>(
  data: MonitorData,
  key: K,
): ResolvedSubsystem<K> {
  const last = data[key];
  const latest = data.snapshot?.[key];
  const zeroActiveNetwork = Boolean(
    key === 'network' && latest && 'interfaceCount' in latest && latest.interfaceCount === 0,
  );
  const latestVerified = Boolean(
    latest &&
      !zeroActiveNetwork &&
      (latest.status === 'ready' || (key === 'swap' && latest.status === 'notConfigured')),
  );
  const aged = Boolean(last && data.now - Date.parse(last.sampledAt) > STALE_AFTER_MS);
  const stale = Boolean(
    last && (!data.active || data.awaitingFresh || data.failure || !latestVerified || aged),
  );
  const sampledAt = last?.sampledAt ?? (latest ? data.snapshot?.sampledAt : undefined);
  const initializing = Boolean(
    !last && !zeroActiveNetwork && latest && 'status' in latest && latest.status === 'initializing',
  );

  const partialReason =
    !stale && latest?.status === 'ready' && latest.issue
      ? formatSubsystemIssue(key, latest.issue.code, true)
      : null;

  let status: string | null = null;
  if (!data.active) {
    status = 'Paused';
  } else if (data.failure) {
    status = data.failure.message;
  } else if (partialReason) {
    status = partialReason;
  } else if (latest && latest.issue) {
    status = formatSubsystemIssue(key, latest.issue.code);
  } else if (zeroActiveNetwork) {
    status = 'No active non-loopback network interfaces.';
  } else if (initializing) {
    status = initializingStatus[key] ?? 'Collecting baseline';
  } else if (data.awaitingFresh || !latest || stale) {
    status = 'Waiting for a fresh sample';
  }

  let badgeLabel: ResolvedSubsystem<K>['badgeLabel'] = 'Live';
  let badgeTone: ResolvedSubsystem<K>['badgeTone'] = 'success';

  if (stale) {
    badgeLabel = 'Stale';
    badgeTone = 'warning';
  } else if (!data.active && !last) {
    badgeLabel = 'Paused';
    badgeTone = 'neutral';
  } else if (partialReason) {
    badgeLabel = 'Partial';
    badgeTone = 'warning';
  } else if (initializing) {
    badgeLabel = 'Sampling';
    badgeTone = 'neutral';
  } else if (!last) {
    if (data.failure) {
      badgeLabel = 'Unavailable';
      badgeTone = 'danger';
    } else if (latest?.status === 'unavailable' || zeroActiveNetwork) {
      badgeLabel = 'Unavailable';
      badgeTone =
        latest?.status !== 'unavailable' ||
        latest.issue.code === 'SOURCE_MISSING' ||
        latest.issue.code === 'COUNTERS_RESET'
          ? 'neutral'
          : 'warning';
    } else {
      badgeLabel = 'Sampling';
      badgeTone = 'neutral';
    }
  }

  return {
    last,
    latest,
    sampledAt,
    stale,
    initializing,
    partialReason,
    status,
    badgeLabel,
    badgeTone,
  };
}

export function metricFeedback(data: MonitorData, metric: 'cpu' | 'memory') {
  const last = data[metric];
  const latest = data.snapshot?.[metric];
  const sampledAt = last?.sampledAt ?? data.snapshot?.sampledAt;
  const aged = last && data.now - Date.parse(last.sampledAt) > STALE_AFTER_MS;
  const stale = Boolean(last && (
    !data.active || data.awaitingFresh || data.failure || latest?.status !== 'ready' || aged
  ));

  let status: string | null = null;
  if (!data.active) status = 'Paused';
  else if (data.failure) status = data.failure.message;
  else if (latest?.issue) status = issueText[latest.issue.code];
  else if (metric === 'cpu' && latest?.status === 'initializing') status = 'Sampling CPU';
  else if (data.awaitingFresh || !latest || !last || aged || stale) status = 'Waiting for a fresh sample';

  const unavailable = Boolean(data.failure || latest?.status === 'unavailable');
  const badgeLabel = stale ? 'Stale' : !data.active ? 'Paused'
    : unavailable ? 'Unavailable' : status ? 'Sampling' : 'Live';
  const badgeTone = stale ? 'warning' : badgeLabel === 'Live' ? 'success' : 'neutral';
  return { status, stale, sampledAt, badgeLabel, badgeTone } as const;
}

export function SampleFeedback({ status, stale, sampledAt }: {
  status: string | null;
  stale: boolean;
  sampledAt?: string;
}) {
  return (
    <div className="system-sample-feedback tabular" data-stale={stale || undefined}>
      <p role="status" className="system-sample-status">{status}</p>
      {stale && sampledAt && (
        <time className="system-sample-time muted" dateTime={sampledAt} title={sampledAt}>
          Last sample {sampledAt.slice(11, 19)} UTC
        </time>
      )}
    </div>
  );
}

export const HistoryChart = memo(function HistoryChart({
  history, field, label, compact = false, timeAxis = false,
}: {
  history: HistoryPoint[];
  field: 'cpuPercent' | 'memoryPercent';
  label: string;
  compact?: boolean;
  timeAxis?: boolean;
}) {
  let connected = false;
  let previousTime = Number.NEGATIVE_INFINITY;
  const times = timeAxis ? history.flatMap(({ sampledAt }) => sampledAt ? [Date.parse(sampledAt)] : []).filter(Number.isFinite) : [];
  const start = times.length ? Math.min(...times) : 0;
  const span = times.length ? Math.max(1, Math.max(...times) - start) : 1;
  const points: { x: number; y: number; startsSegment: boolean }[] = [];
  for (const [index, point] of history.entries()) {
    const percent = point[field];
    if (percent === null) {
      connected = false;
      continue;
    }
    const time = point.sampledAt ? Date.parse(point.sampledAt) : NaN;
    if (timeAxis && !Number.isFinite(time)) {
      connected = false;
      continue;
    }
    points.push({
      x: timeAxis ? 60 * (time - start) / span : 60 - history.length + index,
      y: 23 - percent * 0.22,
      startsSegment: !connected || point.gapBefore || (timeAxis && time <= previousTime),
    });
    previousTime = time;
    connected = true;
  }
  let line = '';
  let area = '';
  let firstX = 0;
  let previousX = 0;
  for (const [index, { x, y, startsSegment }] of points.entries()) {
    const position = x + ',' + y.toFixed(2);
    if (startsSegment) {
      if (index > 0) area += 'L' + previousX + ',23H' + firstX + 'Z ';
      firstX = x;
      area += 'M' + x + ',23L' + position + ' ';
    } else {
      area += 'L' + position + ' ';
    }
    line += (startsSegment ? 'M' : 'L') + position + ' ';
    if (startsSegment && points[index + 1]?.startsSegment !== false) {
      line += 'M' + (x - 0.3) + ',' + y.toFixed(2) + 'h0.6 ';
    }
    previousX = x;
  }
  if (points.length) area += 'L' + previousX + ',23H' + firstX + 'Z';

  return (
    <div className={compact ? "overview-sparkline" : "metric-chart"}>
      {!compact && <div className="metric-axis muted tabular" aria-hidden="true"><span>100%</span><span>50%</span><span>0%</span></div>}
      <svg role="img" aria-label={label} viewBox="-1 0 61 24" preserveAspectRatio="none">
        <path className="metric-chart-grid" d={compact ? "M-1,23H60" : "M-1,1H60 M-1,12H60 M-1,23H60"} />
        <path className="metric-chart-area" d={area.trim()} />
        <path className="metric-chart-line" d={line.trim()} />
      </svg>
    </div>
  );
});
