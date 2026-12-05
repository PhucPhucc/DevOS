import { memo, type ReactNode } from 'react';
import { ArrowDown, ArrowDownUp, ArrowUp, ChevronRight, Gauge, HardDrive, Thermometer } from 'lucide-react';
import { StatusIndicator } from '../../components/ui/status-indicator';
import {
  formatBytes,
  formatRate,
  formatUsagePercent,
  SampleFeedback,
  UsageBar,
  type ResolvedSubsystem,
  type SubsystemKey,
} from './system-display';
import type { HistoryPoint } from './system-monitor';
import { NetworkOverviewTrend } from './system-network';

type BadgeTone = 'success' | 'warning' | 'danger' | 'neutral';

function safeSubsystemText(value: string): string {
  return Array.from(value, (character) => {
    const code = character.codePointAt(0)!;
    const control = code < 32 || (code >= 127 && code <= 159);
    const bidi =
      code === 0x061c ||
      (code >= 0x200e && code <= 0x200f) ||
      (code >= 0x202a && code <= 0x202e) ||
      (code >= 0x2066 && code <= 0x206f);
    return control || bidi ? `\\u{${code.toString(16)}}` : character;
  }).join('');
}

function sameResolved<K extends SubsystemKey>(
  left: ResolvedSubsystem<K>,
  right: ResolvedSubsystem<K>,
): boolean {
  return (
    left.last === right.last &&
    left.latest === right.latest &&
    left.sampledAt === right.sampledAt &&
    left.stale === right.stale &&
    left.initializing === right.initializing &&
    left.partialReason === right.partialReason &&
    left.status === right.status &&
    left.badgeLabel === right.badgeLabel &&
    left.badgeTone === right.badgeTone
  );
}


function combinePairFeedback<A extends SubsystemKey, B extends SubsystemKey>(
  firstLabel: string,
  first: ResolvedSubsystem<A>,
  secondLabel: string,
  second: ResolvedSubsystem<B>,
): {
  badgeLabel: string;
  badgeTone: BadgeTone;
  footerMessage: string | null;
  stale: boolean;
  sampledAt: string | undefined;
} {
  const stale = first.stale || second.stale;
  const pickOlderSample = (left?: string, right?: string) => {
    if (left && right) return left <= right ? left : right;
    return left ?? right;
  };

  if (stale) {
    let reason = first.stale ? first.status : second.status;
    if (first.stale && !second.stale) {
      reason = `${firstLabel}: ${first.status}`;
    } else if (!first.stale && second.stale) {
      reason = `${secondLabel}: ${second.status}`;
    }
    const sampledAt = first.stale && second.stale
      ? pickOlderSample(first.sampledAt, second.sampledAt)
      : (first.stale ? first.sampledAt : second.sampledAt);
    return {
      badgeLabel: 'Stale',
      badgeTone: 'warning',
      footerMessage: reason,
      stale: true,
      sampledAt,
    };
  }

  const sampledAt = first.sampledAt ?? second.sampledAt;

  if (first.partialReason || second.partialReason) {
    const detail = first.partialReason ?? second.partialReason!;
    return {
      badgeLabel: 'Partial',
      badgeTone: 'warning',
      footerMessage: detail,
      stale: false,
      sampledAt,
    };
  }

  const firstUnavailable = !first.last && first.latest?.status === 'unavailable';
  const secondUnavailable = !second.last && second.latest?.status === 'unavailable';

  if (first.last && secondUnavailable) {
    return {
      badgeLabel: 'Partial',
      badgeTone: 'warning',
      footerMessage: second.status,
      stale: false,
      sampledAt,
    };
  }
  if (second.last && firstUnavailable) {
    return {
      badgeLabel: 'Partial',
      badgeTone: 'warning',
      footerMessage: first.status,
      stale: false,
      sampledAt,
    };
  }

  if (first.initializing || second.initializing) {
    const status = first.initializing ? first.status : second.status;
    return {
      badgeLabel: 'Sampling',
      badgeTone: 'neutral',
      footerMessage: status,
      stale: false,
      sampledAt,
    };
  }

  if (first.last && second.last) {
    return {
      badgeLabel: 'Live',
      badgeTone: 'success',
      footerMessage: null,
      stale: false,
      sampledAt,
    };
  }

  if (firstUnavailable && secondUnavailable) {
    const tone: BadgeTone =
      first.badgeTone === 'danger' || second.badgeTone === 'danger'
        ? 'danger'
        : first.badgeTone === 'warning' || second.badgeTone === 'warning'
          ? 'warning'
          : 'neutral';
    return {
      badgeLabel: 'Unavailable',
      badgeTone: tone,
      footerMessage: first.status,
      stale: false,
      sampledAt,
    };
  }

  return {
    badgeLabel: first.badgeLabel,
    badgeTone: first.badgeTone,
    footerMessage: first.status,
    stale: false,
    sampledAt,
  };
}

function SubsystemShell({
  title,
  icon,
  badgeLabel,
  badgeTone,
  footerMessage,
  stale,
  sampledAt,
  onOpenDetails,
  detailsLabel,
  children,
}: {
  title: string;
  icon: ReactNode;
  badgeLabel: string;
  badgeTone: BadgeTone;
  footerMessage: string | null;
  stale: boolean;
  sampledAt?: string;
  onOpenDetails?: () => void;
  detailsLabel?: string;
  children: ReactNode;
}) {
  return (
    <section className="subsystem-card" aria-label={title}>
      <div className="subsystem-heading">
        <h2>{icon}{title}</h2>
        <div className="subsystem-heading-actions">
          <StatusIndicator label={badgeLabel} tone={badgeTone} />
          {onOpenDetails && <button type="button" className="button secondary-button subsystem-details"
            aria-label={detailsLabel} onClick={onOpenDetails}>
            Details <ChevronRight size={14} aria-hidden="true" />
          </button>}
        </div>
      </div>
      <div className="subsystem-body tabular">{children}</div>
      <SampleFeedback status={footerMessage} stale={stale} sampledAt={sampledAt} />
    </section>
  );
}

function unverifiedPlaceholder(resolved: ResolvedSubsystem<SubsystemKey>): string {
  if (resolved.initializing) return 'Collecting baseline…';
  if (resolved.latest?.status === 'unavailable' || resolved.badgeLabel === 'Unavailable') {
    return 'Unavailable';
  }
  if (resolved.badgeLabel === 'Paused') return 'No reading';
  return 'Awaiting sample';
}

export const SwapLoadCard = memo(function SwapLoadCard({
  swap,
  loadAverage,
}: {
  swap: ResolvedSubsystem<'swap'>;
  loadAverage: ResolvedSubsystem<'loadAverage'>;
}) {
  const combined = combinePairFeedback('Swap', swap, 'Load', loadAverage);
  const swapReading = swap.last?.reading;
  const loadReading = loadAverage.last?.reading;
  const swapPct =
    swapReading?.status === 'ready'
      ? formatUsagePercent(swapReading.usedBytes, swapReading.totalBytes)
      : 0;

  return (
    <SubsystemShell
      title="Swap & Load"
      icon={<Gauge size={15} aria-hidden="true" />}
      badgeLabel={combined.badgeLabel}
      badgeTone={combined.badgeTone}
      footerMessage={combined.footerMessage}
      stale={combined.stale}
      sampledAt={combined.sampledAt}
    >
      <div className="subsystem-block">
        <div className="subsystem-row-head">
          <span className="subsystem-label">Swap</span>
          {swapReading?.status === 'ready' ? (
            <span className="subsystem-value">
              {formatBytes(swapReading.usedBytes)}
              <span className="muted"> / {formatBytes(swapReading.totalBytes)}</span>
            </span>
          ) : swapReading?.status === 'notConfigured' ? (
            <span className="subsystem-value">Not configured</span>
          ) : (
            <span className="subsystem-value muted">{unverifiedPlaceholder(swap)}</span>
          )}
        </div>
        {swapReading?.status === 'ready' && <UsageBar percent={swapPct} stale={swap.stale} />}
        <p className="subsystem-detail muted">
          {swapReading?.status === 'ready'
            ? `${swapPct.toFixed(1)}% used · ${formatBytes(swapReading.availableBytes)} free`
            : swapReading?.status === 'notConfigured'
              ? '0 B swap space'
              : swap.latest?.status === 'unavailable'
                ? swap.status
                : 'Kernel swap space'}
        </p>
      </div>

      <div className="subsystem-divider" />

      <div className="subsystem-block">
        <div className="subsystem-row-head">
          <span className="subsystem-label">Load average</span>
          <span className="subsystem-detail muted">
            {loadReading
              ? `${loadReading.logicalCores} logical ${loadReading.logicalCores === 1 ? 'CPU' : 'CPUs'}`
              : '1m · 5m · 15m'}
          </span>
        </div>
        {loadReading ? (
          <dl className="subsystem-load-grid">
            <div>
              <dt className="muted">1m</dt>
              <dd className="subsystem-value">{loadReading.one.toFixed(2)}</dd>
            </div>
            <div>
              <dt className="muted">5m</dt>
              <dd className="subsystem-value">{loadReading.five.toFixed(2)}</dd>
            </div>
            <div>
              <dt className="muted">15m</dt>
              <dd className="subsystem-value">{loadReading.fifteen.toFixed(2)}</dd>
            </div>
          </dl>
        ) : (
          <p className="subsystem-value muted">{unverifiedPlaceholder(loadAverage)}</p>
        )}
      </div>
    </SubsystemShell>
  );
}, (prev, next) => sameResolved(prev.swap, next.swap) && sameResolved(prev.loadAverage, next.loadAverage));

export const StorageDiskCard = memo(function StorageDiskCard({
  storage,
  diskIo,
  onOpenDetails,
}: {
  storage: ResolvedSubsystem<'storage'>;
  diskIo: ResolvedSubsystem<'diskIo'>;
  onOpenDetails?: () => void;
}) {
  const combined = combinePairFeedback('Storage', storage, 'Disk I/O', diskIo);
  const mounts = storage.last?.reading.mounts;
  const diskReading = diskIo.last?.reading;
  const diskPlaceholder = unverifiedPlaceholder(diskIo);
  const diskDetail = diskReading
    ? `Across ${diskReading.deviceCount} whole block ${diskReading.deviceCount === 1 ? 'device' : 'devices'} · ${(diskReading.intervalMs / 1_000).toFixed(1)} s sample`
    : diskIo.initializing && diskIo.latest?.status === 'initializing'
      ? `Across ${diskIo.latest.deviceCount} whole block ${diskIo.latest.deviceCount === 1 ? 'device' : 'devices'} · sampling rate`
      : diskIo.latest?.status === 'unavailable'
        ? diskIo.status
        : 'Whole block device throughput';

  return (
    <SubsystemShell
      title="Storage & Disk I/O"
      icon={<HardDrive size={15} aria-hidden="true" />}
      badgeLabel={combined.badgeLabel}
      badgeTone={combined.badgeTone}
      footerMessage={combined.footerMessage}
      stale={combined.stale}
      sampledAt={combined.sampledAt}
      onOpenDetails={onOpenDetails}
      detailsLabel="Open Storage details"
    >
      <div className="subsystem-block">
        {mounts && mounts.length > 0 ? (
          <div className="subsystem-mounts">
            {mounts.map((mount) => {
              const pct = formatUsagePercent(mount.usedBytes, mount.totalBytes);
              const fsName = safeSubsystemText(mount.filesystem);
              const mpText = safeSubsystemText(mount.mountPoint);
              const scopeText = mount.sharedHome
                ? mount.mountPoint === '/'
                  ? `Shared ${fsName} pool (/ & /home)`
                  : `${mpText} · Shared ${fsName} volume`
                : `${mpText} · ${fsName}`;
              return (
                <div className="subsystem-mount" key={mount.id}>
                  <div className="subsystem-row-head">
                    <span className="subsystem-label">
                      {safeSubsystemText(mount.label)}{' '}
                      <span className="subsystem-mount-scope muted">· {scopeText}</span>
                    </span>
                    <span className="subsystem-value">
                      {formatBytes(mount.usedBytes)}
                      <span className="muted"> / {formatBytes(mount.totalBytes)}</span>
                    </span>
                  </div>
                  <UsageBar percent={pct} stale={storage.stale} />
                  <p className="subsystem-detail muted">
                    {pct.toFixed(1)}% used · {formatBytes(mount.availableBytes)} available
                  </p>
                </div>
              );
            })}
          </div>
        ) : (
          <>
            <div className="subsystem-row-head">
              <span className="subsystem-label">Filesystem capacity</span>
              <span className="subsystem-value muted">{unverifiedPlaceholder(storage)}</span>
            </div>
            <p className="subsystem-detail muted">
              {storage.latest?.status === 'unavailable' ? storage.status : 'Local root and home mounts'}
            </p>
          </>
        )}
      </div>

      <div className="subsystem-divider" />

      <div className="subsystem-block">
        {!onOpenDetails && <h3 className="subsystem-label">Disk throughput</h3>}
        <dl className="subsystem-rate-grid">
          <div>
            <dt className="muted">Disk read</dt>
            <dd className={diskReading ? 'subsystem-value' : 'subsystem-value muted'}>
              {diskReading ? formatRate(diskReading.readBytesPerSec) : diskPlaceholder}
            </dd>
          </div>
          <div>
            <dt className="muted">Disk write</dt>
            <dd className={diskReading ? 'subsystem-value' : 'subsystem-value muted'}>
              {diskReading ? formatRate(diskReading.writeBytesPerSec) : diskPlaceholder}
            </dd>
          </div>
        </dl>
        <p className="subsystem-detail muted">{diskDetail}</p>
      </div>
    </SubsystemShell>
  );
}, (prev, next) => prev.onOpenDetails === next.onOpenDetails
  && sameResolved(prev.storage, next.storage) && sameResolved(prev.diskIo, next.diskIo));

export const NetworkCard = memo(function NetworkCard({
  network,
  history,
  onOpenDetails,
}: {
  network: ResolvedSubsystem<'network'>;
  history?: HistoryPoint[];
  onOpenDetails?: () => void;
}) {
  const reading = network.last?.reading;
  const totals = reading ?? (network.latest?.status === 'initializing' ? network.latest : null);
  const placeholder = unverifiedPlaceholder(network);
  const count = totals?.interfaceCount;
  const context = count && count > 0
    ? `${count} ${count === 1 ? 'interface' : 'interfaces'} in total`
    : '';

  return (
    <SubsystemShell
      title="Network"
      icon={<ArrowDownUp size={15} aria-hidden="true" />}
      badgeLabel={network.badgeLabel}
      badgeTone={network.badgeTone}
      footerMessage={network.status}
      stale={network.stale}
      sampledAt={network.sampledAt}
      onOpenDetails={onOpenDetails}
      detailsLabel="Open Network details"
    >
      <div className="subsystem-block network-overview">
        <dl className="network-overview-rates">
          <div data-direction="rx">
            <dt><ArrowDown size={14} aria-hidden="true" />Download (RX)</dt>
            <dd className={reading ? 'subsystem-value' : 'subsystem-value muted'}>
              {reading ? formatRate(reading.rxBytesPerSec) : placeholder}
            </dd>
            <dd className="network-overview-total muted">
              {context && totals ? `Total ${formatBytes(totals.totalRxBytes)}` : 'Total unknown'}
            </dd>
          </div>
          <div data-direction="tx">
            <dt><ArrowUp size={14} aria-hidden="true" />Upload (TX)</dt>
            <dd className={reading ? 'subsystem-value' : 'subsystem-value muted'}>
              {reading ? formatRate(reading.txBytesPerSec) : placeholder}
            </dd>
            <dd className="network-overview-total muted">
              {context && totals ? `Total ${formatBytes(totals.totalTxBytes)}` : 'Total unknown'}
            </dd>
          </div>
        </dl>
        {context && <p className="network-overview-context muted">
            {context}{reading && ` · ${(reading.intervalMs / 1_000).toFixed(1)} s sample`}
        </p>}
        {history && <NetworkOverviewTrend history={history} />}
      </div>
    </SubsystemShell>
  );
}, (prev, next) => prev.onOpenDetails === next.onOpenDetails && prev.history === next.history
  && sameResolved(prev.network, next.network));

export const ThermalsCard = memo(function ThermalsCard({
  thermals,
}: {
  thermals: ResolvedSubsystem<'thermals'>;
}) {
  const reading = thermals.last?.reading;
  const sensors = reading?.sensors ?? [];
  const footerMessage = thermals.status ?? (reading
    ? `${sensors.length} hardware ${sensors.length === 1 ? 'sensor' : 'sensors'}`
    : null);

  return (
    <SubsystemShell
      title="Thermal Sensors"
      icon={<Thermometer size={15} aria-hidden="true" />}
      badgeLabel={thermals.badgeLabel}
      badgeTone={thermals.badgeTone}
      footerMessage={footerMessage}
      stale={thermals.stale}
      sampledAt={thermals.sampledAt}
    >
      {reading && sensors.length > 0 ? (
        <ul className="thermal-sensor-list" aria-label="Hardware temperature sensors">
          {sensors.map((sensor) => {
            const safeLabel = safeSubsystemText(sensor.label);
            return (
              <li className="thermal-sensor-row" key={sensor.id}>
                <span className="thermal-sensor-label selectable" title={safeLabel}>
                  {safeLabel}
                </span>
                <span className="thermal-sensor-reading">
                  <span className="subsystem-value">{sensor.celsius.toFixed(1)} °C</span>
                  {sensor.criticalCelsius !== null && (
                    <span className="thermal-sensor-crit muted">
                      crit {sensor.criticalCelsius.toFixed(0)} °C
                    </span>
                  )}
                </span>
              </li>
            );
          })}
        </ul>
      ) : (
        <div className="subsystem-block">
          <p className="subsystem-value muted">{unverifiedPlaceholder(thermals)}</p>
          <p className="subsystem-detail muted">
            {thermals.latest?.status === 'unavailable'
              ? thermals.status
              : 'Hardware thermal zones'}
          </p>
        </div>
      )}
    </SubsystemShell>
  );
}, (prev, next) => sameResolved(prev.thermals, next.thermals));
