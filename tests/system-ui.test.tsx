import { expect, test } from 'bun:test';
import { QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { observeWindowAttention } from '../src/app/window-attention';
import { resolveSubsystem } from '../src/features/system/system-display';
import { SystemScreen } from '../src/features/system/system-page';
import {
  emptyMonitor, SystemMonitor, systemMonitorKey, type MonitorData,
} from '../src/features/system/system-monitor';
import {
  NetworkCard, StorageDiskCard, SwapLoadCard, ThermalsCard,
} from '../src/features/system/system-subsystems';
import type { SystemSnapshot } from '../src/ipc/system';

const memory: SystemSnapshot['memory'] = {
  status: 'ready', usedBytes: 2 ** 30, totalBytes: 2 ** 31, availableBytes: 2 ** 30, issue: null,
};
const warming: SystemSnapshot['cpu'] = {
  status: 'initializing', usagePercent: null, intervalMs: null, issue: null,
};
const cpu: SystemSnapshot['cpu'] = {
  status: 'ready', usagePercent: 0, intervalMs: 2_000, issue: null,
};
const denied: SystemSnapshot['memory'] = {
  status: 'unavailable', totalBytes: null, availableBytes: null, usedBytes: null,
  issue: { source: 'memory', code: 'PERMISSION_DENIED', affectedCount: 1 },
};
const baseSubsystems: Omit<SystemSnapshot, 'sampledAt' | 'cpu' | 'memory'> = {
  swap: { status: 'notConfigured', totalBytes: 0, availableBytes: 0, usedBytes: 0, issue: null },
  loadAverage: { status: 'ready', one: 0.2, five: 0.2, fifteen: 0.2, logicalCores: 4, issue: null },
  storage: { status: 'unavailable', mounts: [], issue: { source: 'storage', code: 'SOURCE_MISSING', affectedCount: 0 } },
  diskIo: { status: 'unavailable', readBytesPerSec: null, writeBytesPerSec: null, intervalMs: null, deviceCount: null, issue: { source: 'diskIo', code: 'SOURCE_MISSING', affectedCount: 0 } },
  network: { status: 'unavailable', rxBytesPerSec: null, txBytesPerSec: null, totalRxBytes: null, totalTxBytes: null, intervalMs: null, interfaceCount: null, issue: { source: 'network', code: 'SOURCE_MISSING', affectedCount: 0 } },
  thermals: { status: 'unavailable', sensors: [], issue: { source: 'thermals', code: 'SOURCE_MISSING', affectedCount: 0 } },
};
function makeSnap(sampledAt: string, c: SystemSnapshot['cpu'], m: SystemSnapshot['memory']): SystemSnapshot {
  return { sampledAt, cpu: c, memory: m, ...baseSubsystems };
}
const start = Date.parse('2026-11-23T00:00:00Z');

function timer() {
  let elapsed = 0;
  const tasks = new Map<() => void, number>();
  return {
    elapsed: () => elapsed,
    now: () => start + elapsed,
    schedule(fn: () => void, delay: number) {
      tasks.set(fn, elapsed + delay);
      return () => { tasks.delete(fn); };
    },
    advance(ms: number) {
      elapsed += ms;
      for (const [fn, when] of tasks) {
        if (when > elapsed) continue;
        tasks.delete(fn);
        fn();
      }
    },
    pending: () => tasks.size,
  };
}

test('navigation and manual refresh share the sample and keep one two-second schedule', async () => {
  const time = timer();
  const client = new QueryClient();
  let calls = 0;
  let resolve!: (snapshot: SystemSnapshot) => void;
  const monitor = new SystemMonitor(client, () => {
    calls++;
    return new Promise((done) => { resolve = done; });
  }, time);

  monitor.setAttention('focused');
  time.advance(0);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.fetching).toBe(false);
  const first = monitor.refresh();
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.fetching).toBe(true);
  expect(monitor.refresh()).toBe(first);
  expect(calls).toBe(1);
  time.advance(150);
  resolve(makeSnap(new Date(start).toISOString(), warming, memory));
  await first;
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.fetching).toBe(false);

  expect(time.pending()).toBe(1);
  time.advance(1_849);
  expect(calls).toBe(1);
  time.advance(1);
  expect(calls).toBe(2);
  const second = monitor.refresh();
  resolve(makeSnap(new Date(start + 2_000).toISOString(), cpu, memory));
  await second;
  const data = client.getQueryData<MonitorData>(systemMonitorKey)!;
  expect(data.history.map((point) => point.cpuPercent)).toEqual([null, 0]);
  monitor.setAttention('hidden');
});

test('startup hidden, WebKit hidden and route exit perform no new reads and discard an in-flight result', async () => {
  const time = timer();
  const client = new QueryClient();
  let calls = 0;
  let resolve!: (snapshot: SystemSnapshot) => void;
  const monitor = new SystemMonitor(client, () => {
    calls++;
    return new Promise((done) => { resolve = done; });
  }, time);

  const windowEvents = new EventTarget() as Window;
  const page = Object.assign(new EventTarget(), {
    visibilityState: 'hidden',
    hasFocus: () => true,
  }) as Document;
  const unbind = observeWindowAttention(monitor.setAttention, page, windowEvents);
  time.advance(5_000);
  expect(calls).toBe(0);

  Object.assign(page, { visibilityState: 'visible' });
  page.dispatchEvent(new Event('visibilitychange'));
  time.advance(0);
  const beforePause = monitor.refresh();
  expect(calls).toBe(1);

  Object.assign(page, { visibilityState: 'hidden' });
  page.dispatchEvent(new Event('visibilitychange'));
  time.advance(8_000);
  await monitor.refresh();
  expect(calls).toBe(1);
  resolve(makeSnap(new Date(start).toISOString(), warming, memory));
  await beforePause;
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.snapshot).toBeNull();
  expect(time.pending()).toBe(0);

  Object.assign(page, { visibilityState: 'visible' });
  page.dispatchEvent(new Event('visibilitychange'));
  time.advance(0);
  const resumed = monitor.refresh();
  resolve(makeSnap(new Date(time.now()).toISOString(), warming, memory));
  await resumed;
  expect(calls).toBe(2);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.history[0].gapBefore).toBe(true);

  unbind();
  time.advance(6_000);
  expect(calls).toBe(2);
  expect(time.pending()).toBe(0);
});

test('blur while visible stretches the cadence without dropping an in-flight snapshot', async () => {
  const time = timer();
  const client = new QueryClient();
  const starts: number[] = [];
  let complete!: (snapshot: SystemSnapshot) => void;
  const monitor = new SystemMonitor(client, () => {
    starts.push(time.elapsed());
    return new Promise((resolve) => { complete = resolve; });
  }, time);
  let focused = true;
  const windowEvents = new EventTarget() as Window;
  const page = Object.assign(new EventTarget(), {
    visibilityState: 'visible',
    hasFocus: () => focused,
  }) as Document;
  const unbind = observeWindowAttention(monitor.setAttention, page, windowEvents);
  time.advance(0);
  const initial = monitor.refresh();
  time.advance(300);
  focused = false;
  windowEvents.dispatchEvent(new Event('blur'));
  complete(makeSnap(new Date(start).toISOString(), cpu, memory));
  await initial;

  time.advance(4_699);
  expect(starts).toEqual([0]);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.cpu?.reading.usagePercent).toBe(0);
  time.advance(1);
  const unfocused = monitor.refresh();
  complete(makeSnap(new Date(time.now()).toISOString(), cpu, memory));
  await unfocused;
  time.advance(1_000);
  focused = true;
  windowEvents.dispatchEvent(new Event('focus'));
  time.advance(999);
  expect(starts).toEqual([0, 5_000]);
  time.advance(1);
  expect(starts).toEqual([0, 5_000, 7_000]);
  const focusedRead = monitor.refresh();
  complete(makeSnap(new Date(time.now()).toISOString(), cpu, memory));
  await focusedRead;
  unbind();
  expect(time.pending()).toBe(0);
});

test('a manual refresh served by the native cache leaves the automatic sample on schedule', async () => {
  const time = timer();
  const client = new QueryClient();
  const calls: number[] = [];
  const monitor = new SystemMonitor(client, async () => {
    calls.push(time.elapsed());
    return makeSnap(new Date(start).toISOString(), cpu, memory);
  }, time);

  monitor.setAttention('focused');
  await monitor.refresh();
  time.advance(500);
  await monitor.refresh();
  time.advance(1_500);
  await monitor.refresh();

  expect(calls).toEqual([0, 500, 2_000]);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.history).toHaveLength(1);
  monitor.setAttention('hidden');
});

test('failed reads leave independent last verified values and history is bounded', async () => {
  const time = timer();
  const client = new QueryClient();
  const monitor = new SystemMonitor(client, async () =>
    makeSnap(new Date(time.now()).toISOString(), cpu, time.elapsed() === 0 ? memory : denied),
  time);
  monitor.setAttention('focused');
  await monitor.refresh();
  for (let index = 0; index < 65; index++) {
    time.advance(2_000);
    await monitor.refresh();
  }
  const data = client.getQueryData<MonitorData>(systemMonitorKey)!;
  expect(data.history).toHaveLength(60);
  expect(data.history.every((point) => point.cpuPercent === 0 && point.memoryPercent === null)).toBe(true);
  expect(data.memory?.sampledAt).toBe(new Date(start).toISOString());
  expect(data.cpu?.sampledAt).toBe(new Date(time.now()).toISOString());

  const rendered = renderToStaticMarkup(<SystemScreen data={data} refresh={monitor.refresh} />);
  expect(rendered).toContain('Stale · Permission denied.');
  expect(rendered).toContain('0.0%');
  expect(rendered).toContain('1.0 GiB');
  expect(rendered).toContain(`dateTime="${data.memory?.sampledAt}"`);
  monitor.setAttention('hidden');
});

test('the same chart, value, timestamp and status slots exist across 14 telemetry states', () => {
  const sampledAt = new Date(start).toISOString();
  const active = { ...emptyMonitor, active: true, now: start };
  const current = { ...active, snapshot: makeSnap(sampledAt, cpu, memory),
    cpu: { sampledAt, reading: cpu }, memory: { sampledAt, reading: memory } };
  const warmingSnapshot = makeSnap(sampledAt, warming, denied);
  const failure = { code: 'TIMEOUT', message: 'System sample timed out.', retryable: true } as const;
  const cases: { data: MonitorData; message: string; unknown?: number }[] = [
    { data: emptyMonitor, message: 'Paused', unknown: 2 },
    { data: active, message: 'Waiting for a fresh sample', unknown: 2 },
    { data: { ...active, fetching: true }, message: 'Waiting for a fresh sample', unknown: 2 },
    { data: { ...active, snapshot: { ...warmingSnapshot, memory }, memory: current.memory }, message: 'Sampling CPU', unknown: 1 },
    { data: { ...active, snapshot: warmingSnapshot }, message: 'Permission denied.', unknown: 2 },
    { data: { ...active, snapshot: makeSnap(sampledAt, cpu, denied), cpu: current.cpu }, message: 'Permission denied.', unknown: 1 },
    { data: current, message: 'Current sample', unknown: 0 },
    { data: { ...current, fetching: true }, message: 'Current sample' },
    { data: { ...current, active: false }, message: 'Stale · Paused' },
    { data: { ...current, awaitingFresh: true }, message: 'Stale · Waiting for a fresh sample' },
    { data: { ...current, now: start + 12_001 }, message: 'Stale · Waiting for a fresh sample' },
    { data: { ...current, snapshot: makeSnap(sampledAt, cpu, denied) }, message: 'Stale · Permission denied.' },
    { data: { ...active, failure }, message: failure.message, unknown: 2 },
    { data: { ...current, failure }, message: 'Stale · ' + failure.message },
  ];
  for (const { data, message, unknown } of cases) {
    const markup = renderToStaticMarkup(<SystemScreen data={data} refresh={async () => {}} />);
    expect(markup.match(/class="metric-chart"/g)).toHaveLength(2);
    expect(markup.match(/class="metric-value"/g)).toHaveLength(2);
    expect(markup.match(/class="metric-time muted"/g)).toHaveLength(2);
    expect(markup.match(/class="metric-status"/g)).toHaveLength(2);
    if (unknown !== undefined) expect(markup.match(/>Unknown</g) ?? []).toHaveLength(unknown);
    expect(markup).toContain(message);
  }
});

test('chart fills have separate closed paths when a reading is missing or marked discontinuous', () => {
  const history = [
    { sampledAt: 'a', cpuPercent: 12, memoryPercent: 25, gapBefore: false },
    { sampledAt: 'b', cpuPercent: null, memoryPercent: 30, gapBefore: false },
    { sampledAt: 'c', cpuPercent: 34, memoryPercent: 35, gapBefore: true },
    { sampledAt: 'd', cpuPercent: 56, memoryPercent: 40, gapBefore: false },
  ];
  const markup = renderToStaticMarkup(<SystemScreen
    data={{ ...emptyMonitor, active: true, history }} refresh={async () => {}} cadence="Live · 2s" />);
  const fills = [...markup.matchAll(/class="metric-chart-area" d="([^"]+)"/g)].map(([, path]) => path);
  expect(fills).toHaveLength(2);
  expect(fills.every((path) => path.match(/Z/g)?.length === 2)).toBe(true);
  expect(markup).toContain('Live · 2s');
  expect(markup).not.toContain('aria-busy');
});

test('expanded subsystems transition from initializing baseline to ready rates without faking zero or adding history charts', async () => {
  const time = timer();
  const client = new QueryClient();
  let tick = 0;
  const monitor = new SystemMonitor(
    client,
    async (): Promise<SystemSnapshot> => {
      tick++;
      const sampledAt = new Date(time.now()).toISOString();
      if (tick === 1) {
        return {
          sampledAt,
          cpu: warming,
          memory,
          swap: {
            status: 'ready',
            totalBytes: 8 * 1024 ** 3,
            usedBytes: 2 * 1024 ** 3,
            availableBytes: 6 * 1024 ** 3,
            issue: null,
          },
          loadAverage: {
            status: 'ready',
            one: 1.25,
            five: 0.9,
            fifteen: 0.55,
            logicalCores: 16,
            issue: null,
          },
          storage: {
            status: 'ready',
            mounts: [
              {
                id: 'root',
                label: 'Root & Home',
                mountPoint: '/',
                filesystem: 'btrfs',
                sharedHome: true,
                totalBytes: 500 * 1024 ** 3,
                usedBytes: 125 * 1024 ** 3,
                availableBytes: 375 * 1024 ** 3,
              },
            ],
            issue: null,
          },
          diskIo: {
            status: 'initializing',
            readBytesPerSec: null,
            writeBytesPerSec: null,
            intervalMs: null,
            deviceCount: 2,
            issue: null,
          },
          network: {
            status: 'initializing',
            rxBytesPerSec: null,
            txBytesPerSec: null,
            totalRxBytes: 64 * 1024 ** 2,
            totalTxBytes: 16 * 1024 ** 2,
            intervalMs: null,
            interfaceCount: 2,
            issue: null,
          },
          thermals: {
            status: 'ready',
            sensors: [
              {
                id: 'coretemp:package0',
                label: 'coretemp · Package\u202eid 0',
                celsius: 54.4,
                criticalCelsius: 100,
              },
              {
                id: 'nvme:composite',
                label: 'nvme · Composite',
                celsius: 39.0,
                criticalCelsius: null,
              },
              {
                id: 'hwmon12:temp1',
                label: 'board\\u{202e}sensor',
                celsius: 31.2,
                criticalCelsius: null,
              },
            ],
            issue: null,
          },
        };
      }
      return {
        sampledAt,
        cpu: { status: 'ready', usagePercent: 22.4, intervalMs: 2_000, issue: null },
        memory,
        swap: {
          status: 'ready',
          totalBytes: 8 * 1024 ** 3,
          usedBytes: 2 * 1024 ** 3,
          availableBytes: 6 * 1024 ** 3,
          issue: null,
        },
        loadAverage: {
          status: 'ready',
          one: 1.3,
          five: 0.95,
          fifteen: 0.6,
          logicalCores: 16,
          issue: null,
        },
        storage: {
          status: 'ready',
          mounts: [
            {
              id: 'root',
              label: 'Root & Home',
              mountPoint: '/',
              filesystem: 'btrfs',
              sharedHome: true,
              totalBytes: 500 * 1024 ** 3,
              usedBytes: 125 * 1024 ** 3,
              availableBytes: 375 * 1024 ** 3,
            },
          ],
          issue: null,
        },
        diskIo: {
          status: 'ready',
          readBytesPerSec: 12 * 1024 ** 2,
          writeBytesPerSec: 512 * 1024,
          intervalMs: 2_000,
          deviceCount: 2,
          issue: null,
        },
        network: {
          status: 'ready',
          rxBytesPerSec: 3 * 1024 ** 2,
          txBytesPerSec: 256 * 1024,
          totalRxBytes: 70 * 1024 ** 2,
          totalTxBytes: 16.5 * 1024 ** 2,
          intervalMs: 2_000,
          interfaceCount: 2,
          issue: null,
        },
        thermals: {
          status: 'ready',
          sensors: [
            {
              id: 'coretemp:package0',
              label: 'coretemp · Package\u202eid 0',
              celsius: 56.1,
              criticalCelsius: 100,
            },
          ],
          issue: null,
        },
      };
    },
    time,
  );

  monitor.setAttention('focused');
  await monitor.refresh();
  const initialData = client.getQueryData<MonitorData>(systemMonitorKey)!;
  const initialMarkup = renderToStaticMarkup(
    <div data-motion="reduced">
      <SystemScreen data={initialData} refresh={monitor.refresh} cadence="Live · 2s" />
    </div>,
  );

  expect(initialMarkup.match(/class="metric-chart"/g)).toHaveLength(2);
  expect(initialMarkup.match(/class="subsystem-card"/g)).toHaveLength(4);
  expect(initialMarkup).not.toContain('style=');
  expect(initialMarkup).not.toContain('aria-busy');
  expect(initialMarkup.match(/Collecting baseline…/g)).toHaveLength(4);
  expect(initialMarkup).not.toContain('0 B/s');
  expect(initialMarkup).toContain('Sampling disk I/O');
  expect(initialMarkup).toContain('Sampling network');
  expect(initialMarkup).toContain('2.0 GiB');
  expect(initialMarkup).toContain('25.0% used · 6.0 GiB free');
  expect(initialMarkup).toContain('1.25');
  expect(initialMarkup).toContain('0.90');
  expect(initialMarkup).toContain('0.55');
  expect(initialMarkup).toContain('16 logical CPUs');
  expect(initialMarkup).toContain('Root &amp; Home');
  expect(initialMarkup).toContain('Shared btrfs pool (/ &amp; /home)');
  expect(initialMarkup).toContain('375.0 GiB available');
  expect(initialMarkup).toContain('Total RX 64.0 MiB · TX 16.0 MiB · 2 active interfaces');
  expect(initialMarkup).toContain('coretemp · Package\\u{202e}id 0');
  expect(initialMarkup).toContain('board\\u{202e}sensor');
  expect(initialMarkup).not.toContain('\\\\u{202e}');
  expect(initialMarkup).toContain('54.4 °C');
  expect(initialMarkup).toContain('crit 100 °C');
  expect(initialMarkup).toContain('39.0 °C');
  expect(initialMarkup).toContain('31.2 °C');

  time.advance(2_000);
  await monitor.refresh();
  const readyData = client.getQueryData<MonitorData>(systemMonitorKey)!;
  expect(Object.keys(readyData.history[1])).toEqual(['sampledAt', 'cpuPercent', 'memoryPercent', 'gapBefore']);

  const readyMarkup = renderToStaticMarkup(
    <SystemScreen data={readyData} refresh={monitor.refresh} cadence="Live · 2s" />,
  );
  expect(readyMarkup).not.toContain('Collecting baseline…');
  expect(readyMarkup).toContain('12.0 MiB/s');
  expect(readyMarkup).toContain('512.0 KiB/s');
  expect(readyMarkup).toContain('Across 2 whole block devices · 2.0 s sample');
  expect(readyMarkup).toContain('3.0 MiB/s');
  expect(readyMarkup).toContain('256.0 KiB/s');
  expect(readyMarkup).toContain('56.1 °C');
  expect(readyMarkup).toContain('1 hardware sensor · Current sample');
  monitor.setAttention('hidden');
});

test('expanded subsystems render unconfigured swap, distinct mounts with partial home warning, zero-device disk, loopback-only network, and missing thermals truthfully', () => {
  const sampledAt = new Date(start).toISOString();
  const snapshot: SystemSnapshot = {
    sampledAt,
    cpu,
    memory,
    swap: { status: 'notConfigured', totalBytes: 0, availableBytes: 0, usedBytes: 0, issue: null },
    loadAverage: { status: 'ready', one: 0.05, five: 0.1, fifteen: 0.0, logicalCores: 1, issue: null },
    storage: {
      status: 'ready',
      mounts: [
        {
          id: 'root',
          label: 'Root',
          mountPoint: '/',
          filesystem: 'ext4',
          sharedHome: false,
          totalBytes: 100 * 1024 ** 3,
          usedBytes: 40 * 1024 ** 3,
          availableBytes: 60 * 1024 ** 3,
        },
        {
          id: 'home',
          label: 'Home',
          mountPoint: '/home',
          filesystem: 'xfs',
          sharedHome: false,
          totalBytes: 200 * 1024 ** 3,
          usedBytes: 50 * 1024 ** 3,
          availableBytes: 150 * 1024 ** 3,
        },
      ],
      issue: null,
    },
    diskIo: {
      status: 'unavailable',
      readBytesPerSec: null,
      writeBytesPerSec: null,
      intervalMs: null,
      deviceCount: null,
      issue: { source: 'diskIo', code: 'SOURCE_MISSING', affectedCount: 0 },
    },
    network: {
      status: 'unavailable',
      rxBytesPerSec: null,
      txBytesPerSec: null,
      totalRxBytes: null,
      totalTxBytes: null,
      intervalMs: null,
      interfaceCount: null,
      issue: { source: 'network', code: 'SOURCE_MISSING', affectedCount: 0 },
    },
    thermals: {
      status: 'unavailable',
      sensors: [],
      issue: { source: 'thermals', code: 'SOURCE_MISSING', affectedCount: 0 },
    },
  };

  const data: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: start,
    snapshot,
    cpu: { sampledAt, reading: cpu },
    memory: { sampledAt, reading: memory },
    swap: { sampledAt, reading: { status: 'notConfigured', totalBytes: 0, availableBytes: 0, usedBytes: 0, issue: null } },
    loadAverage: { sampledAt, reading: { status: 'ready', one: 0.05, five: 0.1, fifteen: 0.0, logicalCores: 1, issue: null } },
    storage: {
      sampledAt,
      reading: snapshot.storage as Extract<NonNullable<SystemSnapshot['storage']>, { status: 'ready' }>,
    },
  };

  const markup = renderToStaticMarkup(<SystemScreen data={data} refresh={async () => {}} />);
  expect(markup).toContain('Not configured');
  expect(markup).toContain('0 B swap space');
  expect(markup).not.toContain('NaN');
  expect(markup).toContain('1 logical CPU');
  expect(markup).toContain('/ · ext4');
  expect(markup).toContain('/home · xfs');
  expect(markup).toContain('No whole block devices exposed.');
  expect(markup).toContain('Partial · No whole block devices exposed.');
  expect(markup).not.toContain('0 B/s');
  expect(markup).toContain('No active non-loopback network interfaces.');
  expect(markup).toContain('No readable hardware thermal sensors exposed.');
  expect(markup).not.toContain('0.0 °C');

  // Partial storage warning when / succeeds and $HOME is on skipped network/FUSE mount.
  const partialStorage: Extract<NonNullable<SystemSnapshot['storage']>, { status: 'ready' }> = {
    status: 'ready',
    mounts: [
      {
        id: 'root',
        label: 'Root',
        mountPoint: '/',
        filesystem: 'ext4',
        sharedHome: false,
        totalBytes: 100 * 1024 ** 3,
        usedBytes: 40 * 1024 ** 3,
        availableBytes: 60 * 1024 ** 3,
      },
    ],
    issue: { source: 'storage', code: 'UNSUPPORTED_FS', affectedCount: 1 },
  };
  const readyDisk: Extract<NonNullable<SystemSnapshot['diskIo']>, { status: 'ready' }> = {
    status: 'ready',
    readBytesPerSec: 1024,
    writeBytesPerSec: 2048,
    intervalMs: 2_000,
    deviceCount: 1,
    issue: null,
  };
  const partialMarkup = renderToStaticMarkup(
    <SystemScreen
      data={{
        ...data,
        snapshot: { ...snapshot, storage: partialStorage, diskIo: readyDisk },
        storage: { sampledAt, reading: partialStorage },
        diskIo: { sampledAt, reading: readyDisk },
      }}
      refresh={async () => {}}
    />,
  );
  expect(partialMarkup).toContain('Partial · Home folder uses an unsupported network or virtual filesystem.');
  expect(partialMarkup).not.toContain('Stale ·');

  const rootUnsupportedStorage: Extract<NonNullable<SystemSnapshot['storage']>, { status: 'unavailable' }> = {
    status: 'unavailable',
    mounts: [],
    issue: { source: 'storage', code: 'UNSUPPORTED_FS', affectedCount: 1 },
  };
  const rootUnsupportedMarkup = renderToStaticMarkup(
    <SystemScreen
      data={{
        ...data,
        snapshot: { ...snapshot, storage: rootUnsupportedStorage, diskIo: readyDisk },
        storage: null,
        diskIo: { sampledAt, reading: readyDisk },
      }}
      refresh={async () => {}}
    />,
  );
  expect(rootUnsupportedMarkup).toContain('Unsupported network or virtual filesystem skipped.');
  expect(rootUnsupportedMarkup).not.toContain('Home folder uses an unsupported network or virtual filesystem.');
});

test('per-subsystem failures and IPC errors retain independent last verified readings and UTC timestamps', async () => {
  const time = timer();
  const client = new QueryClient();
  const firstStamp = new Date(start).toISOString();
  const secondStamp = new Date(start + 2_000).toISOString();
  let call = 0;

  const monitor = new SystemMonitor(
    client,
    async (): Promise<SystemSnapshot> => {
      call++;
      if (call === 1) {
        return {
          sampledAt: firstStamp,
          cpu,
          memory,
          swap: { status: 'notConfigured', totalBytes: 0, availableBytes: 0, usedBytes: 0, issue: null },
          loadAverage: { status: 'ready', one: 2.1, five: 1.8, fifteen: 1.4, logicalCores: 8, issue: null },
          storage: {
            status: 'ready',
            mounts: [
              {
                id: 'root',
                label: 'Root & Home',
                mountPoint: '/',
                filesystem: 'btrfs',
                sharedHome: true,
                totalBytes: 256 * 1024 ** 3,
                usedBytes: 64 * 1024 ** 3,
                availableBytes: 192 * 1024 ** 3,
              },
            ],
            issue: null,
          },
          diskIo: {
            status: 'ready',
            readBytesPerSec: 4 * 1024 ** 2,
            writeBytesPerSec: 1024 ** 2,
            intervalMs: 2_000,
            deviceCount: 1,
            issue: null,
          },
          network: {
            status: 'ready',
            rxBytesPerSec: 512 * 1024,
            txBytesPerSec: 64 * 1024,
            totalRxBytes: 10 * 1024 ** 2,
            totalTxBytes: 2 * 1024 ** 2,
            intervalMs: 2_000,
            interfaceCount: 1,
            issue: null,
          },
          thermals: {
            status: 'ready',
            sensors: [{ id: 'k10temp:tctl', label: 'k10temp · Tctl', celsius: 48.5, criticalCelsius: 95 }],
            issue: null,
          },
        };
      }
      if (call === 2) {
        return {
          sampledAt: secondStamp,
          cpu,
          memory,
          swap: { status: 'notConfigured', totalBytes: 0, availableBytes: 0, usedBytes: 0, issue: null },
          loadAverage: {
            status: 'unavailable',
            one: null,
            five: null,
            fifteen: null,
            logicalCores: null,
            issue: { source: 'loadAverage', code: 'READ_FAILED', affectedCount: 1 },
          },
          storage: {
            status: 'ready',
            mounts: [
              {
                id: 'root',
                label: 'Root & Home',
                mountPoint: '/',
                filesystem: 'btrfs',
                sharedHome: true,
                totalBytes: 256 * 1024 ** 3,
                usedBytes: 64 * 1024 ** 3,
                availableBytes: 192 * 1024 ** 3,
              },
            ],
            issue: null,
          },
          diskIo: {
            status: 'unavailable',
            readBytesPerSec: null,
            writeBytesPerSec: null,
            intervalMs: null,
            deviceCount: null,
            issue: { source: 'diskIo', code: 'COUNTERS_RESET', affectedCount: 1 },
          },
          network: {
            status: 'ready',
            rxBytesPerSec: 1024 * 1024,
            txBytesPerSec: 128 * 1024,
            totalRxBytes: 12 * 1024 ** 2,
            totalTxBytes: 2.25 * 1024 ** 2,
            intervalMs: 2_000,
            interfaceCount: 1,
            issue: null,
          },
          thermals: {
            status: 'unavailable',
            sensors: [],
            issue: { source: 'thermals', code: 'PERMISSION_DENIED', affectedCount: 1 },
          },
        };
      }
      throw { code: 'TIMEOUT', message: 'System snapshot timed out.', retryable: true };
    },
    time,
  );

  monitor.setAttention('focused');
  await monitor.refresh();
  time.advance(2_000);
  await monitor.refresh();

  const partialFailureData = client.getQueryData<MonitorData>(systemMonitorKey)!;
  expect(partialFailureData.swap?.sampledAt).toBe(secondStamp);
  expect(partialFailureData.loadAverage?.sampledAt).toBe(firstStamp);
  expect(partialFailureData.storage?.sampledAt).toBe(secondStamp);
  expect(partialFailureData.diskIo?.sampledAt).toBe(firstStamp);
  expect(partialFailureData.network?.sampledAt).toBe(secondStamp);
  expect(partialFailureData.thermals?.sampledAt).toBe(firstStamp);

  const partialMarkup = renderToStaticMarkup(
    <SystemScreen data={partialFailureData} refresh={monitor.refresh} />,
  );
  expect(partialMarkup).toContain('2.10');
  expect(partialMarkup).toContain('Stale · Load: Kernel data could not be read.');
  expect(partialMarkup).toContain('4.0 MiB/s');
  expect(partialMarkup).toContain('Stale · Disk I/O: Disk I/O counters reset.');
  expect(partialMarkup).toContain('1.0 MiB/s');
  expect(partialMarkup).toContain('48.5 °C');
  expect(partialMarkup).toContain('Stale · Permission denied.');
  expect(partialMarkup).toContain(`dateTime="${firstStamp}"`);
  expect(partialMarkup).toContain(`dateTime="${secondStamp}"`);

  time.advance(2_000);
  await monitor.refresh();
  const timeoutData = client.getQueryData<MonitorData>(systemMonitorKey)!;
  const timeoutMarkup = renderToStaticMarkup(
    <SystemScreen data={timeoutData} refresh={monitor.refresh} />,
  );
  expect(timeoutMarkup).toContain('Not configured');
  expect(timeoutMarkup).toContain('Stale · System snapshot timed out.');
  expect(timeoutMarkup).toContain('1.0 MiB/s');
  expect(timeoutMarkup).toContain('48.5 °C');
  monitor.setAttention('hidden');
});

test('subsystem React.memo comparators skip re-renders on manual refresh start and cadence changes while updating on new samples', () => {
  type MemoCard<P> = { compare: ((prev: P, next: P) => boolean) | null };
  const swapLoadCompare = (SwapLoadCard as unknown as MemoCard<{
    swap: ReturnType<typeof resolveSubsystem<'swap'>>;
    loadAverage: ReturnType<typeof resolveSubsystem<'loadAverage'>>;
  }>).compare;
  const storageDiskCompare = (StorageDiskCard as unknown as MemoCard<{
    storage: ReturnType<typeof resolveSubsystem<'storage'>>;
    diskIo: ReturnType<typeof resolveSubsystem<'diskIo'>>;
  }>).compare;
  const networkCompare = (NetworkCard as unknown as MemoCard<{
    network: ReturnType<typeof resolveSubsystem<'network'>>;
  }>).compare;
  const thermalsCompare = (ThermalsCard as unknown as MemoCard<{
    thermals: ReturnType<typeof resolveSubsystem<'thermals'>>;
  }>).compare;

  expect(typeof swapLoadCompare).toBe('function');
  expect(typeof storageDiskCompare).toBe('function');
  expect(typeof networkCompare).toBe('function');
  expect(typeof thermalsCompare).toBe('function');

  const sampledAt = new Date(start).toISOString();
  const nextSampledAt = new Date(start + 2_000).toISOString();
  const swap: Extract<NonNullable<SystemSnapshot['swap']>, { status: 'ready' }> = {
    status: 'ready',
    totalBytes: 8 * 1024 ** 3,
    usedBytes: 1024 ** 3,
    availableBytes: 7 * 1024 ** 3,
    issue: null,
  };
  const loadAverage: Extract<NonNullable<SystemSnapshot['loadAverage']>, { status: 'ready' }> = {
    status: 'ready',
    one: 0.75,
    five: 0.5,
    fifteen: 0.25,
    logicalCores: 8,
    issue: null,
  };
  const storage: Extract<NonNullable<SystemSnapshot['storage']>, { status: 'ready' }> = {
    status: 'ready',
    mounts: [
      {
        id: 'root',
        label: 'Root & Home',
        mountPoint: '/',
        filesystem: 'btrfs',
        sharedHome: true,
        totalBytes: 256 * 1024 ** 3,
        usedBytes: 64 * 1024 ** 3,
        availableBytes: 192 * 1024 ** 3,
      },
    ],
    issue: null,
  };
  const diskIo: Extract<NonNullable<SystemSnapshot['diskIo']>, { status: 'ready' }> = {
    status: 'ready',
    readBytesPerSec: 2048,
    writeBytesPerSec: 1024,
    intervalMs: 2_000,
    deviceCount: 1,
    issue: null,
  };
  const network: Extract<NonNullable<SystemSnapshot['network']>, { status: 'ready' }> = {
    status: 'ready',
    rxBytesPerSec: 4096,
    txBytesPerSec: 512,
    totalRxBytes: 65536,
    totalTxBytes: 8192,
    intervalMs: 2_000,
    interfaceCount: 1,
    issue: null,
  };
  const thermals: Extract<NonNullable<SystemSnapshot['thermals']>, { status: 'ready' }> = {
    status: 'ready',
    sensors: [{ id: 'coretemp:package0', label: 'CPU', celsius: 47.0, criticalCelsius: 100 }],
    issue: null,
  };
  const snapshot: SystemSnapshot = {
    sampledAt,
    cpu,
    memory,
    swap,
    loadAverage,
    storage,
    diskIo,
    network,
    thermals,
  };
  const baseData: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: start,
    snapshot,
    cpu: { sampledAt, reading: cpu },
    memory: { sampledAt, reading: memory },
    swap: { sampledAt, reading: swap },
    loadAverage: { sampledAt, reading: loadAverage },
    storage: { sampledAt, reading: storage },
    diskIo: { sampledAt, reading: diskIo },
    network: { sampledAt, reading: network },
    thermals: { sampledAt, reading: thermals },
  };

  // Manual refresh start (fetching: false -> true) and focus/blur cadence re-renders produce new wrapper objects with identical fields.
  const fetchingData: MonitorData = { ...baseData, fetching: true };
  expect(
    swapLoadCompare!(
      { swap: resolveSubsystem(baseData, 'swap'), loadAverage: resolveSubsystem(baseData, 'loadAverage') },
      { swap: resolveSubsystem(fetchingData, 'swap'), loadAverage: resolveSubsystem(fetchingData, 'loadAverage') },
    ),
  ).toBe(true);
  expect(
    storageDiskCompare!(
      { storage: resolveSubsystem(baseData, 'storage'), diskIo: resolveSubsystem(baseData, 'diskIo') },
      { storage: resolveSubsystem(fetchingData, 'storage'), diskIo: resolveSubsystem(fetchingData, 'diskIo') },
    ),
  ).toBe(true);
  expect(
    networkCompare!(
      { network: resolveSubsystem(baseData, 'network') },
      { network: resolveSubsystem(fetchingData, 'network') },
    ),
  ).toBe(true);
  expect(
    thermalsCompare!(
      { thermals: resolveSubsystem(baseData, 'thermals') },
      { thermals: resolveSubsystem(fetchingData, 'thermals') },
    ),
  ).toBe(true);

  // Pausing or advancing to a new sample changes resolved fields and triggers re-render.
  const pausedData: MonitorData = { ...baseData, active: false };
  expect(
    swapLoadCompare!(
      { swap: resolveSubsystem(baseData, 'swap'), loadAverage: resolveSubsystem(baseData, 'loadAverage') },
      { swap: resolveSubsystem(pausedData, 'swap'), loadAverage: resolveSubsystem(pausedData, 'loadAverage') },
    ),
  ).toBe(false);

  const nextThermals = { ...thermals, sensors: [{ id: 'coretemp:package0', label: 'CPU', celsius: 49.5, criticalCelsius: 100 }] };
  const nextData: MonitorData = {
    ...baseData,
    snapshot: { ...snapshot, sampledAt: nextSampledAt, thermals: nextThermals },
    thermals: { sampledAt: nextSampledAt, reading: nextThermals },
  };
  expect(
    thermalsCompare!(
      { thermals: resolveSubsystem(baseData, 'thermals') },
      { thermals: resolveSubsystem(nextData, 'thermals') },
    ),
  ).toBe(false);
});

test('inactive or zero-interface network never renders Ready with 0 B/s', async () => {
  const sampledAt = new Date(start).toISOString();
  const unavailableNetworkSnapshot: SystemSnapshot = {
    sampledAt,
    cpu,
    memory,
    swap: { status: 'notConfigured', totalBytes: 0, availableBytes: 0, usedBytes: 0, issue: null },
    loadAverage: { status: 'ready', one: 0.1, five: 0.1, fifteen: 0.1, logicalCores: 4, issue: null },
    storage: { status: 'unavailable', mounts: [], issue: { source: 'storage', code: 'SOURCE_MISSING', affectedCount: 0 } },
    diskIo: {
      status: 'unavailable',
      readBytesPerSec: null,
      writeBytesPerSec: null,
      intervalMs: null,
      deviceCount: null,
      issue: { source: 'diskIo', code: 'SOURCE_MISSING', affectedCount: 0 },
    },
    network: {
      status: 'unavailable',
      rxBytesPerSec: null,
      txBytesPerSec: null,
      totalRxBytes: null,
      totalTxBytes: null,
      intervalMs: null,
      interfaceCount: null,
      issue: { source: 'network', code: 'SOURCE_MISSING', affectedCount: 0 },
    },
    thermals: { status: 'unavailable', sensors: [], issue: { source: 'thermals', code: 'SOURCE_MISSING', affectedCount: 0 } },
  };

  const client = new QueryClient();
  const time = timer();
  const monitor = new SystemMonitor(
    client,
    async (): Promise<SystemSnapshot> => ({
      ...unavailableNetworkSnapshot,
      network: {
        status: 'ready',
        rxBytesPerSec: 0,
        txBytesPerSec: 0,
        totalRxBytes: 0,
        totalTxBytes: 0,
        intervalMs: 2_000,
        interfaceCount: 0,
        issue: null,
      },
    }),
    time,
  );
  monitor.setAttention('focused');
  await monitor.refresh();
  const zeroIfaceData = client.getQueryData<MonitorData>(systemMonitorKey)!;
  const unavailableMarkup = renderToStaticMarkup(
    <NetworkCard network={resolveSubsystem({ ...emptyMonitor, active: true, now: start, snapshot: unavailableNetworkSnapshot }, 'network')} />,
  );
  const zeroIfaceMarkup = renderToStaticMarkup(
    <NetworkCard network={resolveSubsystem(zeroIfaceData, 'network')} />,
  );
  monitor.setAttention('hidden');

  expect({
    unavailableShowsNoActiveMessage: unavailableMarkup.includes('No active non-loopback network interfaces.'),
    unavailableAvoidsZeroRate: !unavailableMarkup.includes('0 B/s'),
    zeroIfaceRecordedAsVerified: zeroIfaceData.network !== null,
    zeroIfaceShowsFakeZeroRate: zeroIfaceMarkup.includes('0 B/s'),
  }).toEqual({
    unavailableShowsNoActiveMessage: true,
    unavailableAvoidsZeroRate: true,
    zeroIfaceRecordedAsVerified: false,
    zeroIfaceShowsFakeZeroRate: false,
  });
});
