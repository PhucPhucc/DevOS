import { memo } from 'react';
import type { SystemIssueCode } from '../../ipc/system';
import type { HistoryPoint, MonitorData } from './system-monitor';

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

export function formatBytes(bytes: number) {
  let unit = 0;
  while (bytes >= 1_024 && unit < units.length - 1) {
    bytes /= 1_024;
    unit++;
  }
  return `${unit === 0 ? bytes : bytes.toFixed(1)} ${units[unit]}`;
}

export function metricFeedback(data: MonitorData, metric: 'cpu' | 'memory') {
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

export const HistoryChart = memo(function HistoryChart({
  history, field, label, compact = false,
}: {
  history: HistoryPoint[];
  field: 'cpuPercent' | 'memoryPercent';
  label: string;
  compact?: boolean;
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
