import { expect, test } from 'bun:test';
import { QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { DataTable } from '../src/components/ui/data-table';
import { observeWindowAttention } from '../src/app/window-attention';
import { resolveSubsystem } from '../src/features/system/system-display';
import { GpuPanel, hasIntelSetupIssue } from '../src/features/system/system-gpu';
import { intelCompanionFamily } from '../src/features/system/system-gpu-setup';
import { emptyGpu, recordGpu } from '../src/features/system/gpu-readings';
import { NetworkPanel } from '../src/features/system/system-network';
import { applySystemTabSelection, SystemScreen } from '../src/features/system/system-page';
import { emptyProcesses, recordProcesses } from '../src/features/system/process-readings';
import {
  areProcessesPanelPropsEqual,
  computeContextMenuBuckets,
  defaultProcessSort,
  executeProcessSignal,
  filterProcesses,
  nextProcessSort,
  PROCESS_PAGE_SIZE,
  ProcessesPanel,
  processesSampleIsStale,
  resolveProcessSelection,
  sortProcesses,
  type ProcessActionNotice,
  type ProcessContextMenuState,
} from '../src/features/system/system-processes';
import {
  emptyMonitor, SystemMonitor, systemMonitorKey, type MonitorData,
} from '../src/features/system/system-monitor';
import {
  NetworkCard, StorageDiskCard, SwapLoadCard, ThermalsCard,
} from '../src/features/system/system-subsystems';
import type { GpuDevice, ProcessesSnapshot, SystemProcess, SystemSnapshot } from '../src/ipc/system';
import { monitoringIntervals } from '../src/ipc/settings';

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
  network: { status: 'unavailable', rxBytesPerSec: null, txBytesPerSec: null, totalRxBytes: null, totalTxBytes: null, intervalMs: null, interfaceCount: null, interfaces: null, issue: { source: 'network', code: 'SOURCE_MISSING', affectedCount: 0 } },
  thermals: { status: 'unavailable', sensors: [], issue: { source: 'thermals', code: 'SOURCE_MISSING', affectedCount: 0 } },
};
function makeSnap(sampledAt: string, c: SystemSnapshot['cpu'], m: SystemSnapshot['memory']): SystemSnapshot {
  return { sampledAt, cpu: c, memory: m, ...baseSubsystems };
}
const start = Date.parse('2026-11-23T00:00:00Z');

const gpuDevice: GpuDevice = {
  id: '0000:01:00.0', name: 'NVIDIA GPU', vendor: 'nvidia', driver: 'nvidia',
  utilizationPercent: { value: 0, issue: null },
  memoryUsedBytes: { value: 512 * 1024 * 1024, issue: null },
  memoryTotalBytes: { value: 4 * 1024 ** 3, issue: null },
  temperatureCelsius: { value: null, issue: 'unsupported' },
  powerWatts: { value: null, issue: 'permissionDenied' },
};

const intelSetupDevice: GpuDevice = {
  ...gpuDevice, id: '0000:00:02.0', name: 'Intel GPU', vendor: 'intel', driver: 'i915',
  utilizationPercent: { value: null, issue: 'unsupported' },
  memoryKind: 'shared', memoryUsedBytes: { value: null, issue: 'unsupported' },
  memoryTotalBytes: { value: null, issue: 'unsupported' },
  powerWatts: { value: null, issue: 'permissionDenied' },
  intelCounterAccess: 'helperMissing',
};

test('the Intel setup explanation follows the current helper issue and keeps numerical reasons', () => {
  const reasons = [
    ['helperMissing', 'The optional Intel GPU helper is missing.'],
    ['accountNotAuthorized', 'This Linux account is outside the Intel GPU helper group.'],
    ['helperUnavailable', 'DevOS could not use the Intel GPU helper.'],
  ] as const;
  for (const [intelCounterAccess, explanation] of reasons) {
    const gpu = recordGpu(emptyGpu, {
      sampledAt: new Date(start).toISOString(), devices: [{ ...intelSetupDevice, intelCounterAccess }, gpuDevice],
      issue: null, truncated: false,
    }, true, 60);
    const data = { ...emptyMonitor, active: true, now: start, gpu };
    const markup = renderToStaticMarkup(<GpuPanel data={data} />);
    expect(hasIntelSetupIssue(data)).toBe(true);
    expect(markup).toContain(explanation);
    expect(markup).toContain('>Setup guide</button>');
    expect(markup).toContain('aria-expanded="false"');
    expect(markup).toContain('Permission denied');
    expect(markup).not.toContain('Get the optional');

    const stale = { ...data, now: start + 12_001 };
    expect(hasIntelSetupIssue(stale)).toBe(false);
    expect(renderToStaticMarkup(<GpuPanel data={stale} />)).not.toContain('Setup guide');
  }
});

test('sleeping or unsupported Intel readings and a new baseline do not show setup guidance', () => {
  const readings = [
    { ...intelSetupDevice, utilizationPercent: { value: null, issue: 'sleeping' } },
    { ...intelSetupDevice, intelCounterAccess: undefined, powerWatts: { value: null, issue: 'unsupported' } },
    { ...intelSetupDevice, intelCounterAccess: undefined, powerWatts: { value: null, issue: 'sampling' } },
  ] as const satisfies readonly GpuDevice[];
  for (const [index, device] of readings.entries()) {
    const gpu = recordGpu(emptyGpu, {
      sampledAt: new Date(start).toISOString(), devices: [device], issue: null, truncated: false,
    }, true, 60);
    const data = { ...emptyMonitor, active: true, now: start, gpu };
    const markup = renderToStaticMarkup(<GpuPanel data={data} />);
    expect(hasIntelSetupIssue(data)).toBe(false);
    expect(markup).not.toContain('Setup guide');
    expect(markup).toContain(['Sleeping', 'Unsupported', 'Collecting baseline…'][index]!);
  }
});

test('the Intel helper guide recognizes supported distro IDs and leaves unknown IDs to manual choice', () => {
  expect(intelCompanionFamily('fedora')).toBe('fedora');
  expect(intelCompanionFamily('ubuntu')).toBe('debian');
  expect(intelCompanionFamily('debian')).toBe('debian');
  expect(intelCompanionFamily('arch')).toBe('arch');
  expect(intelCompanionFamily('unknown-derivative')).toBeUndefined();
  expect(intelCompanionFamily(null)).toBeUndefined();
});

test('Intel clock is a live measurement independent of GPU utilization and memory coverage', () => {
  const unavailable = { value: null, issue: 'unsupported' } as const;
  const intel: GpuDevice = {
    id: '0000:00:02.0', name: 'Intel GPU', vendor: 'intel', driver: 'i915',
    clockMhz: { value: 1450, issue: null },
    memoryKind: 'shared',
    utilizationPercent: unavailable, memoryUsedBytes: unavailable, memoryTotalBytes: unavailable,
    temperatureCelsius: unavailable, powerWatts: unavailable,
    engines: [
      { id: 'rcs0', label: 'Render 0', utilizationPercent: { value: 18.5, issue: null } },
      { id: 'vcs0', label: 'Video 0', utilizationPercent: { value: null, issue: 'permissionDenied' } },
    ],
  };
  const gpu = recordGpu(emptyGpu, {
    sampledAt: new Date(start).toISOString(), devices: [intel], issue: null, truncated: false,
  }, true, 60);
  const markup = renderToStaticMarkup(<GpuPanel data={{ ...emptyMonitor, active: true, now: start, gpu }} />);
  expect(markup).toContain('1450 MHz');
  expect(markup).toContain('>Live<');
  expect(markup).toContain('Shared system memory');
  expect(markup).toContain('No GPU sensor');
  expect(markup).toContain('Render 0');
  expect(markup).toContain('18.5%');
  expect(markup).toContain('Permission denied');
  expect(markup).not.toContain('GPU utilization history');
  expect(markup).not.toContain('0.0%');
});

test('the GPU tab shows both devices at once and charts each device using its own samples', () => {
  const unknown = { value: null, issue: 'unsupported' } as const;
  const intel: GpuDevice = {
    ...gpuDevice, id: '0000:00:02.0', name: 'Intel GPU', vendor: 'intel', driver: 'i915',
    memoryKind: 'shared', memoryUsedBytes: unknown, memoryTotalBytes: unknown,
    utilizationPercent: unknown, clockMhz: { value: 1450, issue: null },
    engines: [{ id: 'rcs0', label: 'Render 0', utilizationPercent: { value: 18.5, issue: null } }],
  };
  const gpu = recordGpu(emptyGpu, {
    sampledAt: new Date(start).toISOString(), devices: [intel, gpuDevice], issue: null, truncated: false,
  }, true, 60);
  const markup = renderToStaticMarkup(<GpuPanel data={{ ...emptyMonitor, active: true, now: start, gpu }} />);
  const [, intelCard, nvidiaCard] = markup.split('<section class="panel gpu-panel"');
  expect(intelCard).toContain('Intel GPU');
  expect(intelCard).toContain('Render 0');
  expect(intelCard).toContain('class="subsystem-bar-fill" width="18.5"');
  expect(intelCard).toContain('Shared system memory');
  expect(intelCard).not.toContain('GPU memory usage history');
  expect(nvidiaCard).toContain('NVIDIA GPU');
  expect(nvidiaCard).toContain('0.0%');
  expect(nvidiaCard).toContain('GPU utilization for NVIDIA GPU');
  expect(nvidiaCard).toContain('GPU memory usage history');
  expect(nvidiaCard).not.toContain('Render 0');
  expect(nvidiaCard).not.toContain('gpu-engine-list');
  expect(markup).not.toContain('<select');
});

test('GPU engine bars distinguish zero, denied access and a stale measurement', () => {
  const sampledAt = new Date(start).toISOString();
  const intel: GpuDevice = {
    ...gpuDevice, vendor: 'intel', driver: 'i915',
    engines: [
      { id: 'render', label: 'Render 0', utilizationPercent: { value: 12, issue: null } },
      { id: 'copy', label: 'Copy 0', utilizationPercent: { value: 0, issue: null } },
      { id: 'video', label: 'Video 0', utilizationPercent: { value: null, issue: 'permissionDenied' } },
    ],
  };
  const gpu = recordGpu(emptyGpu, { sampledAt, devices: [intel], issue: null, truncated: false }, true, 60);
  const data = { ...emptyMonitor, active: true, now: start, gpu };
  const current = renderToStaticMarkup(<GpuPanel data={data} />);
  expect(current).toContain('class="subsystem-bar-fill" width="0.0"');
  expect(current).toContain('<dt>Video 0</dt><dd class="gpu-value-note muted">Permission denied</dd>');
  const stale = renderToStaticMarkup(<GpuPanel data={{ ...data, active: false }} />);
  expect(stale).toContain('aria-hidden="true" data-stale="true"');
  expect(stale).toContain(`dateTime="${sampledAt}"`);
});

function networkSnap(at: number, rx: number): SystemSnapshot {
  return {
    ...makeSnap(new Date(at).toISOString(), cpu, memory),
    network: {
      status: 'ready', rxBytesPerSec: rx, txBytesPerSec: 2048, totalRxBytes: 4096, totalTxBytes: 8192,
      interfaceCount: 1, intervalMs: 2000, issue: null,
      interfaces: [
        { id: 'eth0:1', name: 'eth0', linkState: 'up', includedInTotal: true,
          status: 'ready', rxBytesPerSec: rx, txBytesPerSec: 2048, totalRxBytes: 4096, totalTxBytes: 8192, issue: null },
        { id: 'tun0:2', name: 'tun0', linkState: 'unknown', includedInTotal: false,
          status: 'initializing', rxBytesPerSec: null, txBytesPerSec: null, totalRxBytes: 32, totalTxBytes: 64, issue: null },
      ],
    },
  };
}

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

test('Network shows measured zero, per-interface baseline and stale inventory with its original time', async () => {
  const time = timer();
  const client = new QueryClient();
  let snapshot = networkSnap(start, 0);
  const monitor = new SystemMonitor(client, async () => snapshot, time);
  const read = () => client.getQueryData<MonitorData>(systemMonitorKey)!;
  monitor.setAttention('focused');
  await monitor.refresh();
  const render = () => renderToStaticMarkup(<NetworkPanel data={read()} />);
  const markup = render();
  expect(markup).toContain('0 B/s');
  expect(markup).toContain('<td>Yes</td>');
  expect(markup).toContain('<td>No</td>');
  expect(markup).toContain('Sampling');
  expect(markup).toContain('>Live</span>');
  expect(markup).not.toContain('Current sample');
  expect(read().history[0].network?.interfaces['eth0:1']).toEqual([0, 2048]);
  expect(read().history[0].network?.interfaces['tun0:2']).toBeUndefined();

  snapshot = {
    ...makeSnap(new Date(start + 2000).toISOString(), cpu, memory),
    network: {
      status: 'unavailable', rxBytesPerSec: null, txBytesPerSec: null, totalRxBytes: null, totalTxBytes: null,
      intervalMs: null, interfaceCount: null, interfaces: null,
      issue: { source: 'network', code: 'PERMISSION_DENIED', affectedCount: 1 },
    },
  };
  time.advance(2000);
  await monitor.refresh();
  expect(render()).toContain('Permission denied.');
  expect(render()).toContain('Stale');
  expect(render()).toContain('2026-11-23 00:00:00 UTC');
  expect(read().history[1].network?.total).toBeNull();

  snapshot = networkSnap(start + 6000, 4096);
  time.advance(4000);
  await monitor.refresh();
  const rxPath = render().match(/class="network-rx" d="([^"]+)"/)?.[1];
  expect(rxPath?.match(/M/g)).toHaveLength(2);
  expect(rxPath).not.toContain('L');
  monitor.setRequested(false);
  client.clear();
});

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

test('GPU demand follows tab selection and retains per-field stale data and bounded history', async () => {
  const time = timer();
  const client = new QueryClient();
  const selections: boolean[] = [];
  let device = gpuDevice;
  const monitor = new SystemMonitor(client, async () => {
    const sampledAt = new Date(time.now()).toISOString();
    return { ...makeSnap(sampledAt, cpu, memory), gpu: { sampledAt, devices: [device], issue: null, truncated: false } };
  }, time, {
    configure: async () => {},
    read: async () => [],
    selectGpu: async (selected) => { selections.push(selected); },
  });
  const data = () => client.getQueryData<MonitorData>(systemMonitorKey)!;
  monitor.setAttention('focused');
  await monitor.refresh();
  expect(data().gpu.history).toHaveLength(0);
  monitor.setGpuSelected(true);
  await Promise.resolve();
  await Promise.resolve();
  await monitor.refresh();
  expect(selections).toEqual([true]);
  let markup = renderToStaticMarkup(<GpuPanel data={data()} />);
  expect(markup).toContain('0.0%');
  expect(markup).toContain('512.0 MiB used');
  expect(markup).toContain('Unsupported');
  expect(markup).toContain('Permission denied');

  device = { ...gpuDevice, utilizationPercent: { value: null, issue: 'sleeping' } };
  time.advance(2_000);
  await monitor.refresh();
  markup = renderToStaticMarkup(<GpuPanel data={data()} />);
  expect(markup).toContain('Stale');
  expect(markup).toContain('Sleeping');
  expect(markup).toContain('00:00:00 UTC');
  expect(data().gpu.history[1].devices[0].utilizationPercent.value).toBeNull();

  for (let index = 0; index < 61; index++) {
    time.advance(2_000);
    await monitor.refresh();
  }
  expect(data().gpu.history).toHaveLength(60);
  expect(data().cpu?.reading.usagePercent).toBe(0);
  monitor.setAttention('hidden');
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  expect(selections).toEqual([true, false]);
  monitor.setAttention('focused');
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  expect(selections).toEqual([true, false, true]);
  monitor.setRequested(false);
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  expect(selections).toEqual([true, false, true, false]);
  client.clear();
});

test('checking Intel GPU access twice shares one refresh and waits for a fresh GPU sample', async () => {
  const time = timer();
  const client = new QueryClient();
  let calls = 0;
  let observedAt = start;
  let device = intelSetupDevice;
  const monitor = new SystemMonitor(client, async () => {
    calls++;
    const sampledAt = new Date(observedAt).toISOString();
    return { ...makeSnap(sampledAt, cpu, memory), gpu: { sampledAt, devices: [device], issue: null, truncated: false } };
  }, time, { configure: async () => {}, read: async () => [], selectGpu: async () => {} });
  const data = () => client.getQueryData<MonitorData>(systemMonitorKey)!;

  monitor.setAttention('focused');
  monitor.setGpuSelected(true);
  await Promise.resolve();
  await Promise.resolve();
  await monitor.refresh();
  expect(hasIntelSetupIssue(data())).toBe(true);

  time.advance(500);
  device = { ...intelSetupDevice, intelCounterAccess: undefined, powerWatts: { value: 0, issue: null } };
  const before = calls;
  const cached = monitor.refresh();
  expect(monitor.refresh()).toBe(cached);
  await cached;
  expect(calls).toBe(before + 1);
  expect(hasIntelSetupIssue(data())).toBe(true);

  observedAt = time.now();
  await monitor.refresh();
  expect(hasIntelSetupIssue(data())).toBe(false);
  expect(renderToStaticMarkup(<GpuPanel data={data()} />)).toContain('0.0 W');
  monitor.setRequested(false);
  client.clear();
});

for (const interval of monitoringIntervals) {
  test(`adaptive schedules ${interval}ms focused and at least 5000ms unfocused`, async () => {
    const time = timer();
    const client = new QueryClient();
    let reads = 0;
    const monitor = new SystemMonitor(client, async () => {
      reads++;
      return makeSnap(new Date(time.now()).toISOString(), cpu, memory);
    }, time);

    monitor.setPreferences('adaptive', interval);
    monitor.setAttention('focused');
    await monitor.refresh();
    time.advance(interval - 1);
    expect(reads).toBe(1);
    time.advance(1);
    await monitor.refresh();
    expect(reads).toBe(2);
    monitor.setAttention('unfocused');
    time.advance(Math.max(5_000, interval) - 1);
    expect(reads).toBe(2);
    time.advance(1);
    await monitor.refresh();
    expect(reads).toBe(3);
    monitor.setAttention('hidden');
    time.advance(20_000);
    expect(reads).toBe(3);
    expect(time.pending()).toBe(0);
    client.clear();
  });
}

test('continuous resumes from native history without renderer polls while hidden and stops off-route', async () => {
  const time = timer();
  const client = new QueryClient();
  const actions: boolean[] = [];
  const refreshes: boolean[] = [];
  const cursors: Array<number | null> = [];
  const first = makeSnap(new Date(start).toISOString(), warming, memory);
  const second = networkSnap(start + 1_000, 4096);
  const samples = [{ sequence: 1, snapshot: first as SystemSnapshot | null }];
  const monitor = new SystemMonitor(client, async () => {
    throw new Error('Continuous should use the native buffer.');
  }, time, {
    configure: async (active) => { actions.push(active); },
    read: async (refresh, cursor) => {
      refreshes.push(refresh);
      cursors.push(cursor);
      return samples.filter(({ sequence }) => cursor === null || sequence > cursor);
    },
  });
  monitor.setPreferences('continuous', 1_000);
  expect(actions).toEqual([]);
  monitor.setAttention('focused');
  await Promise.resolve();
  await Promise.resolve();
  time.advance(0);
  await monitor.refresh();
  expect(actions).toEqual([true]);
  expect(refreshes).toEqual([false]);
  monitor.setAttention('hidden');
  samples.push({ sequence: 2, snapshot: second }, { sequence: 3, snapshot: null });
  time.advance(3_000);
  expect(actions).toEqual([true]);
  expect(refreshes).toEqual([false]);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.cadence).toBe('Continuous · 1s');

  monitor.setAttention('unfocused');
  await monitor.refresh();
  expect(refreshes).toEqual([false, true]);
  expect(cursors).toEqual([null, 1]);
  const data = client.getQueryData<MonitorData>(systemMonitorKey)!;
  expect(data.history[1].network?.interfaces['eth0:1']).toEqual([4096, 2048]);
  expect(data.history.map((point) => point.sampledAt)).toEqual([first.sampledAt, second.sampledAt, null]);
  expect(data.history[1].gapBefore).toBe(false);
  expect(data.failure?.code).toBe('INTERNAL');
  monitor.setRequested(false);
  await Promise.resolve();
  await Promise.resolve();
  expect(actions).toEqual([true, false]);
  expect(time.pending()).toBe(0);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.cadence).toBe('Paused');
  client.clear();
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
  expect(rendered).toContain('>Stale</span>');
  expect(rendered).toContain('>Permission denied.</p>');
  expect(rendered).toContain('0.0%');
  expect(rendered).toContain('1.0 GiB');
  expect(rendered).toContain(`dateTime="${data.memory?.sampledAt}"`);
  monitor.setAttention('hidden');
});

test('each Overview metric card keeps its value and chart together and shows one state badge', () => {
  const sampledAt = new Date(start).toISOString();
  const active = { ...emptyMonitor, active: true, now: start };
  const current = { ...active, snapshot: makeSnap(sampledAt, cpu, memory),
    cpu: { sampledAt, reading: cpu }, memory: { sampledAt, reading: memory } };
  const warmingSnapshot = makeSnap(sampledAt, warming, denied);
  const failure = { code: 'TIMEOUT', message: 'System sample timed out.', retryable: true } as const;
  const cases: { data: MonitorData; badges: [string, string]; message?: string; unknown?: number }[] = [
    { data: emptyMonitor, badges: ['Paused', 'Paused'], unknown: 2 },
    { data: active, badges: ['Sampling', 'Sampling'], message: 'Waiting for a fresh sample', unknown: 2 },
    { data: { ...active, fetching: true }, badges: ['Sampling', 'Sampling'], message: 'Waiting for a fresh sample', unknown: 2 },
    { data: { ...active, snapshot: { ...warmingSnapshot, memory }, memory: current.memory }, badges: ['Sampling', 'Live'], message: 'Sampling CPU', unknown: 1 },
    { data: { ...active, snapshot: warmingSnapshot }, badges: ['Sampling', 'Unavailable'], message: 'Permission denied.', unknown: 2 },
    { data: { ...active, snapshot: makeSnap(sampledAt, cpu, denied), cpu: current.cpu }, badges: ['Live', 'Unavailable'], message: 'Permission denied.', unknown: 1 },
    { data: current, badges: ['Live', 'Live'], unknown: 0 },
    { data: { ...current, fetching: true }, badges: ['Live', 'Live'] },
    { data: { ...current, active: false }, badges: ['Stale', 'Stale'], message: 'Paused' },
    { data: { ...current, awaitingFresh: true }, badges: ['Stale', 'Stale'], message: 'Waiting for a fresh sample' },
    { data: { ...current, now: start + 12_001 }, badges: ['Stale', 'Stale'], message: 'Waiting for a fresh sample' },
    { data: { ...current, snapshot: makeSnap(sampledAt, cpu, denied) }, badges: ['Live', 'Stale'], message: 'Permission denied.' },
    { data: { ...active, failure }, badges: ['Unavailable', 'Unavailable'], message: failure.message, unknown: 2 },
    { data: { ...current, failure }, badges: ['Stale', 'Stale'], message: failure.message },
  ];
  for (const { data, badges, message, unknown } of cases) {
    const markup = renderToStaticMarkup(<SystemScreen data={data} refresh={async () => {}} />);
    const cards = [...markup.matchAll(/<section class="metric-summary" aria-label="(?:CPU|RAM)">([\s\S]*?)<\/section>/g)]
      .map((match) => match[1]);
    expect(cards).toHaveLength(2);
    for (const [index, card] of cards.entries()) {
      expect(card.match(/class="status-indicator"/g)).toHaveLength(1);
      expect(card).toContain('>' + badges[index] + '</span>');
      expect(card).toContain('class="metric-chart"');
      expect(card).toContain('class="metric-value"');
      expect(card).toContain('class="system-sample-status"');
      if (badges[index] === 'Stale') expect(card).toContain(`dateTime="${sampledAt}"`);
      else expect(card).not.toContain('Last sample');
    }
    if (unknown !== undefined) expect(markup.match(/>Unknown</g) ?? []).toHaveLength(unknown);
    if (message) expect(cards.join('')).toContain('>' + message + '</p>');
    expect(markup).not.toContain('Current sample');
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

test('expanded subsystems transition from baseline to measured rates and Overview traffic history', async () => {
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
            interfaceCount: 2, interfaces: null,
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
          interfaceCount: 2, interfaces: null,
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
  expect(initialMarkup).toContain('Waiting for a measured rate');
  expect(initialMarkup).toContain('2.0 GiB');
  expect(initialMarkup).toContain('25.0% used · 6.0 GiB free');
  expect(initialMarkup).toContain('1.25');
  expect(initialMarkup).toContain('0.90');
  expect(initialMarkup).toContain('0.55');
  expect(initialMarkup).toContain('16 logical CPUs');
  expect(initialMarkup).toContain('Root &amp; Home');
  expect(initialMarkup).toContain('Shared btrfs pool (/ &amp; /home)');
  expect(initialMarkup).toContain('375.0 GiB available');
  expect(initialMarkup).toContain('Total 64.0 MiB');
  expect(initialMarkup).toContain('Total 16.0 MiB');
  expect(initialMarkup).toContain('2 interfaces in total');
  expect(initialMarkup).toContain('aria-label="Open Network details"');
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
  expect(Object.keys(readyData.history[1])).toEqual(['sampledAt', 'cpuPercent', 'memoryPercent', 'gapBefore', 'network']);

  const readyMarkup = renderToStaticMarkup(
    <SystemScreen data={readyData} refresh={monitor.refresh} cadence="Live · 2s" />,
  );
  expect(readyMarkup).not.toContain('Collecting baseline…');
  expect(readyMarkup).toContain('12.0 MiB/s');
  expect(readyMarkup).toContain('512.0 KiB/s');
  expect(readyMarkup).toContain('Across 2 whole block devices · 2.0 s sample');
  expect(readyMarkup).toContain('3.0 MiB/s');
  expect(readyMarkup).toContain('256.0 KiB/s');
  expect(readyMarkup).toContain('2 interfaces in total · 2.0 s sample');
  expect(readyMarkup).toContain('aria-label="Aggregate download and upload over time"');
  expect(readyMarkup).toMatch(/class="network-rx" d="M[^"]+"/);
  expect(readyMarkup).toMatch(/class="network-tx" d="M[^"]+"/);
  expect(readyMarkup).not.toContain('Waiting for a measured rate');
  expect(readyMarkup).toContain('56.1 °C');
  expect(readyMarkup).toContain('>1 hardware sensor</p>');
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
      interfaceCount: null, interfaces: null,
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
  expect(markup).toContain('>Partial</span>');
  expect(markup).toContain('>No whole block devices exposed.</p>');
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
  expect(partialMarkup).toContain('>Partial</span>');
  expect(partialMarkup).toContain('>Home folder uses an unsupported network or virtual filesystem.</p>');
  expect(partialMarkup).not.toContain('>Stale</span>');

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
            interfaceCount: 1, interfaces: null,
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
            interfaceCount: 1, interfaces: null,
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
  expect(partialMarkup).toContain('>Load: Kernel data could not be read.</p>');
  expect(partialMarkup).toContain('4.0 MiB/s');
  expect(partialMarkup).toContain('>Disk I/O: Disk I/O counters reset.</p>');
  expect(partialMarkup).toContain('1.0 MiB/s');
  expect(partialMarkup).toContain('48.5 °C');
  expect(partialMarkup).toContain('>Permission denied.</p>');
  expect(partialMarkup).toContain(`dateTime="${firstStamp}"`);
  expect(partialMarkup).toContain(`dateTime="${secondStamp}"`);

  time.advance(2_000);
  await monitor.refresh();
  const timeoutData = client.getQueryData<MonitorData>(systemMonitorKey)!;
  const timeoutMarkup = renderToStaticMarkup(
    <SystemScreen data={timeoutData} refresh={monitor.refresh} />,
  );
  expect(timeoutMarkup).toContain('Not configured');
  expect(timeoutMarkup).toContain('>Stale</span>');
  expect(timeoutMarkup).toContain('>System snapshot timed out.</p>');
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
    interfaceCount: 1, interfaces: null,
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
      interfaceCount: null, interfaces: null,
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
        interfaceCount: 0, interfaces: null,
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

test('process demand follows tab selection and retains last verified inventory across unavailable reads', async () => {
  const time = timer();
  const client = new QueryClient();
  const selections: boolean[] = [];
  let processes: SystemSnapshot['processes'] = {
    sampledAt: new Date(start).toISOString(),
    status: 'ready',
    processes: [
      {
        id: '101:55',
        pid: 101,
        name: 'worker',
        cpuStatus: 'initializing',
        cpuPercent: null,
        cpuIssue: null,
        memoryBytes: 8 * 1024 ** 2,
      },
    ],
    truncated: false,
    issue: null,
  };
  const monitor = new SystemMonitor(
    client,
    async () => {
      const sampledAt = new Date(time.now()).toISOString();
      return { ...makeSnap(sampledAt, cpu, memory), processes: processes ? { ...processes, sampledAt } : undefined };
    },
    time,
    {
      configure: async () => {},
      read: async () => [],
      selectProcesses: async (selected) => { selections.push(selected); },
    },
  );
  const data = () => client.getQueryData<MonitorData>(systemMonitorKey)!;

  monitor.setAttention('focused');
  await monitor.refresh();
  expect(data().processes.verified).toBeNull();

  monitor.setProcessesSelected(true);
  await Promise.resolve();
  await Promise.resolve();
  await monitor.refresh();
  expect(selections).toEqual([true]);
  expect(data().processes.verified?.processes).toHaveLength(1);
  const firstStamp = data().processes.verified?.sampledAt;

  // Next sample fails with PermissionDenied -> snapshot unavailable, verified list retained with original timestamp.
  processes = {
    sampledAt: new Date(start + 2_000).toISOString(),
    status: 'unavailable',
    processes: null,
    truncated: false,
    issue: { source: 'processes', code: 'PERMISSION_DENIED', affectedCount: 1 },
  };
  time.advance(2_000);
  await monitor.refresh();
  expect(data().processes.snapshot?.status).toBe('unavailable');
  expect(data().processes.verified?.sampledAt).toBe(firstStamp);
  expect(data().processes.verified?.processes[0]?.id).toBe('101:55');

  monitor.setAttention('hidden');
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  expect(selections).toEqual([true, false]);
  monitor.setAttention('focused');
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  expect(selections).toEqual([true, false, true]);
  monitor.setRequested(false);
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  expect(selections).toEqual([true, false, true, false]);
  client.clear();
});

function makeProcess(
  pid: number,
  name: string,
  overrides: Partial<SystemProcess> = {},
): SystemProcess {
  return {
    id: overrides.id ?? `${pid}:1000`,
    pid,
    name,
    cpuStatus: 'ready',
    cpuPercent: 0,
    cpuIssue: null,
    memoryBytes: 0,
    ...overrides,
  };
}

function makeProcessSnapshot(
  sampledAt: string,
  processes: SystemProcess[] | null,
  overrides: Partial<ProcessesSnapshot> = {},
): ProcessesSnapshot {
  return {
    sampledAt,
    status: processes === null ? 'unavailable' : 'ready',
    processes,
    truncated: false,
    issue: null,
    ...overrides,
  };
}

test('SystemScreen exposes six tabs, mounts ProcessesPanel only when active, and toggles process demand on tab changes', () => {
  const sampledAt = '2026-04-16T08:00:00.000Z';
  const processesSnapshot = makeProcessSnapshot(sampledAt, [
    makeProcess(42, 'cargo', { cpuPercent: 18.4, memoryBytes: 256 * 1024 * 1024 }),
  ]);
  const data: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: Date.parse(sampledAt),
    processes: recordProcesses(emptyProcesses, processesSnapshot),
  };

  const overviewMarkup = renderToStaticMarkup(
    <SystemScreen data={data} refresh={async () => {}} />,
  );
  const tabCount = overviewMarkup.match(/class="system-tab"/g)?.length ?? 0;
  expect(tabCount).toBe(6);
  expect(overviewMarkup).toContain('id="system-tab-processes"');
  expect(overviewMarkup).toContain('id="system-panel-processes" class="system-tab-panel" data-system-tab="processes" role="tabpanel" aria-labelledby="system-tab-processes" hidden=""');
  expect(overviewMarkup).not.toContain('class="processes-panel"');

  const processesMarkup = renderToStaticMarkup(
    <SystemScreen data={data} refresh={async () => {}} initialTab="processes" />,
  );
  expect(processesMarkup).toContain('id="system-tab-processes" type="button" role="tab" class="system-tab" aria-selected="true"');
  expect(processesMarkup).toContain('class="processes-panel"');
  expect(processesMarkup).toContain('cargo');

  const gpuCalls: boolean[] = [];
  const procCalls: boolean[] = [];
  expect(
    applySystemTabSelection('processes', {
      onGpuSelected: (value) => gpuCalls.push(value),
      onProcessesSelected: (value) => procCalls.push(value),
    }),
  ).toBe(5);
  expect(
    applySystemTabSelection('gpu', {
      onGpuSelected: (value) => gpuCalls.push(value),
      onProcessesSelected: (value) => procCalls.push(value),
    }),
  ).toBe(4);
  expect(
    applySystemTabSelection('overview', {
      onGpuSelected: (value) => gpuCalls.push(value),
      onProcessesSelected: (value) => procCalls.push(value),
    }),
  ).toBe(0);
  expect(gpuCalls).toEqual([false, true, false]);
  expect(procCalls).toEqual([true, false, false]);
});

test('filterProcesses, nextProcessSort, sortProcesses, and table markup handle CPU states, zero memory, and aria-sort', () => {
  const highCpu = makeProcess(200, 'rustc', { cpuPercent: 48.5, memoryBytes: 512 * 1024 * 1024 });
  const lowCpu = makeProcess(120, 'Alpha', { cpuPercent: 12.0, memoryBytes: 128 * 1024 * 1024 });
  const measuredZero = makeProcess(80, 'idle-daemon', { cpuPercent: 0, memoryBytes: 0 });
  const initializing = makeProcess(50, 'warmup-task', {
    cpuStatus: 'initializing',
    cpuPercent: null,
    memoryBytes: 64 * 1024 * 1024,
  });
  const unavailable = makeProcess(90, 'restricted-task', {
    cpuStatus: 'unavailable',
    cpuPercent: null,
    cpuIssue: 'PERMISSION_DENIED',
    memoryBytes: 16 * 1024 * 1024,
  });
  const list = [unavailable, measuredZero, lowCpu, initializing, highCpu];

  expect(filterProcesses(list, 'alpha').map((item) => item.pid)).toEqual([120]);
  expect(filterProcesses(list, '80').map((item) => item.pid)).toEqual([80]);
  expect(filterProcesses(list, '   ').length).toBe(5);

  const cpuAsc = nextProcessSort(defaultProcessSort, 'cpu');
  expect(cpuAsc).toEqual({ field: 'cpu', direction: 'asc' });
  const pidAsc = nextProcessSort(defaultProcessSort, 'pid');
  expect(pidAsc).toEqual({ field: 'pid', direction: 'asc' });
  expect(nextProcessSort(pidAsc, 'pid')).toEqual({ field: 'pid', direction: 'desc' });
  expect(nextProcessSort(pidAsc, 'memory')).toEqual({ field: 'memory', direction: 'desc' });
  expect(nextProcessSort(pidAsc, 'name')).toEqual({ field: 'name', direction: 'asc' });

  // Measured 0.0% sorts above Sampling and Unknown even in ascending CPU order.
  expect(sortProcesses(list, defaultProcessSort).map((item) => item.pid)).toEqual([200, 120, 80, 50, 90]);
  expect(sortProcesses(list, cpuAsc).map((item) => item.pid)).toEqual([80, 120, 200, 50, 90]);
  expect(sortProcesses(list, { field: 'memory', direction: 'desc' }).map((item) => item.pid)).toEqual([200, 120, 50, 90, 80]);
  expect(sortProcesses(list, { field: 'pid', direction: 'asc' }).map((item) => item.pid)).toEqual([50, 80, 90, 120, 200]);
  expect(sortProcesses(list, { field: 'name', direction: 'asc' }).map((item) => item.name)).toEqual([
    'Alpha',
    'idle-daemon',
    'restricted-task',
    'rustc',
    'warmup-task',
  ]);

  const sampledAt = '2026-04-16T08:00:00.000Z';
  const data: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: Date.parse(sampledAt),
    processes: recordProcesses(emptyProcesses, makeProcessSnapshot(sampledAt, list)),
  };

  const defaultMarkup = renderToStaticMarkup(<ProcessesPanel data={data} />);
  expect(defaultMarkup).toContain('data-column="cpu" aria-sort="descending"');
  expect(defaultMarkup).toContain('data-column="name" aria-sort="none"');
  expect(defaultMarkup).toContain('data-column="pid" aria-sort="none"');
  expect(defaultMarkup).toContain('data-column="memory" aria-sort="none"');
  expect(defaultMarkup).toContain('48.5%');
  expect(defaultMarkup).toContain('0.0%');
  expect(defaultMarkup).toContain('0 B');
  expect(defaultMarkup).toContain('Sampling');
  expect(defaultMarkup).toContain('Unknown');
  expect(defaultMarkup.indexOf('rustc')).toBeLessThan(defaultMarkup.indexOf('Alpha'));
  expect(defaultMarkup.indexOf('idle-daemon')).toBeLessThan(defaultMarkup.indexOf('warmup-task'));
  expect(defaultMarkup.indexOf('warmup-task')).toBeLessThan(defaultMarkup.indexOf('restricted-task'));
  // Unselected ProcessesPanel keeps 0 inline action buttons and no context menu.
  expect(defaultMarkup).not.toContain('End process');
  expect(defaultMarkup).not.toContain('Force kill');
  expect(defaultMarkup).not.toContain('Kill');
  expect(defaultMarkup).not.toContain('Terminate');
  expect(defaultMarkup).not.toContain('role="menu"');
  expect(defaultMarkup).not.toContain('style=');

  const pidMarkup = renderToStaticMarkup(<ProcessesPanel data={data} initialSort={pidAsc} />);
  expect(pidMarkup).toContain('data-column="pid" aria-sort="ascending"');
  expect(pidMarkup).toContain('data-column="cpu" aria-sort="none"');
  expect(pidMarkup.indexOf('warmup-task')).toBeLessThan(pidMarkup.indexOf('rustc'));

  const noMatchMarkup = renderToStaticMarkup(<ProcessesPanel data={data} initialQuery="not-running" />);
  expect(noMatchMarkup).toContain('No matching processes');
  expect(noMatchMarkup).toContain('Clear search');
  expect(noMatchMarkup).toContain('0 of 5 processes');
});

test('process selection tracks identity across refreshes, handles cross-page jumps, and flags PID reuse without selecting the replacement', () => {
  const firstBatch = Array.from({ length: 120 }, (_, index) =>
    makeProcess(1000 + index, `worker-${index}`, {
      id: `${1000 + index}:500`,
      cpuPercent: 120 - index,
      memoryBytes: (120 - index) * 1024 * 1024,
    }),
  );
  const sampledAt = '2026-04-16T08:00:00.000Z';
  const pageData: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: Date.parse(sampledAt),
    processes: recordProcesses(emptyProcesses, makeProcessSnapshot(sampledAt, firstBatch)),
  };

  const pageOneMarkup = renderToStaticMarkup(<ProcessesPanel data={pageData} />);
  expect(pageOneMarkup).toContain('120 processes');
  expect(pageOneMarkup).toContain('Page 1 of 2');
  expect(pageOneMarkup).toContain('disabled=""');
  expect(pageOneMarkup.match(/data-table-row-button="true"/g)?.length).toBe(PROCESS_PAGE_SIZE);

  const pageTwoMarkup = renderToStaticMarkup(<ProcessesPanel data={pageData} initialPage={1} />);
  expect(pageTwoMarkup).toContain('Page 2 of 2');
  expect(pageTwoMarkup.match(/data-table-row-button="true"/g)?.length).toBe(20);

  const targetOnPageTwo = { id: '1105:500', pid: 1105, name: 'worker-105' };
  const resolvedPageTwo = resolveProcessSelection(targetOnPageTwo, firstBatch, true, firstBatch, 0, PROCESS_PAGE_SIZE);
  expect(resolvedPageTwo.status).toBe('active');
  expect(resolvedPageTwo.targetPage).toBe(1);
  expect(resolvedPageTwo.tableSelectedId).toBe('');

  const crossPageMarkup = renderToStaticMarkup(
    <ProcessesPanel data={pageData} initialPage={0} initialSelection={targetOnPageTwo} />,
  );
  expect(crossPageMarkup).toContain('aria-label="Selected process"');
  expect(crossPageMarkup).toContain('worker-105');
  expect(crossPageMarkup).toContain('Show page 2');
  expect(crossPageMarkup).toContain('Clear');
  expect(crossPageMarkup).not.toContain('data-selected="true"');

  const hiddenBySearchMarkup = renderToStaticMarkup(
    <ProcessesPanel data={pageData} initialQuery="worker-0" initialSelection={targetOnPageTwo} />,
  );
  expect(hiddenBySearchMarkup).toContain('Hidden by search');

  // Target process exits and OS reuses its PID 1105 with a new starttime.
  const replaced = makeProcess(1105, 'new-worker', {
    id: '1105:9999',
    cpuPercent: 95,
    memoryBytes: 64 * 1024 * 1024,
  });
  const afterReuse = firstBatch.map((item) => (item.pid === 1105 ? replaced : item));
  const resolvedAfterExit = resolveProcessSelection(
    targetOnPageTwo,
    afterReuse,
    true,
    afterReuse,
    0,
    PROCESS_PAGE_SIZE,
  );
  expect(resolvedAfterExit.status).toBe('exited');
  expect(resolvedAfterExit.tableSelectedId).toBe('');
  expect(resolvedAfterExit.reusedPidProcess?.id).toBe('1105:9999');

  const reuseData: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: Date.parse(sampledAt),
    processes: recordProcesses(emptyProcesses, makeProcessSnapshot(sampledAt, afterReuse)),
  };
  const exitedMarkup = renderToStaticMarkup(
    <ProcessesPanel data={reuseData} initialSelection={targetOnPageTwo} />,
  );
  expect(exitedMarkup).toContain('data-exited="true"');
  expect(exitedMarkup).toContain('Exited');
  expect(exitedMarkup).toContain('Process worker-105 (PID 1105) exited.');
  expect(exitedMarkup).toContain('PID 1105 is now assigned to new-worker.');
  expect(exitedMarkup).toContain('Dismiss');
  expect(exitedMarkup).not.toContain('data-selected="true"');
});

test('ProcessesPanel renders Sampling, Paused, Unavailable, Stale, and Partial/Truncated states accurately', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const baseTime = Date.parse(t0);

  const samplingMarkup = renderToStaticMarkup(
    <ProcessesPanel data={{ ...emptyMonitor, active: true, now: baseTime }} />,
  );
  expect(samplingMarkup).toContain('>Sampling</span>');
  expect(samplingMarkup).toContain('Sampling running processes');
  expect(samplingMarkup).toContain('Waiting for a fresh sample');
  expect(samplingMarkup).not.toContain('/proc');

  const pausedMarkup = renderToStaticMarkup(
    <ProcessesPanel data={{ ...emptyMonitor, active: false, now: baseTime }} />,
  );
  expect(pausedMarkup).toContain('>Paused</span>');
  expect(pausedMarkup).toContain('Process monitoring paused');

  const unavailableSnap = makeProcessSnapshot(t0, null, {
    status: 'unavailable',
    issue: { source: 'processes', code: 'PERMISSION_DENIED', affectedCount: 1 },
  });
  const unavailableMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{
        ...emptyMonitor,
        active: true,
        now: baseTime,
        processes: recordProcesses(emptyProcesses, unavailableSnap),
      }}
    />,
  );
  expect(unavailableMarkup).toContain('>Unavailable</span>');
  expect(unavailableMarkup).toContain('Process list unavailable');

  const partialSnap = makeProcessSnapshot(t0, [makeProcess(11, 'systemd', { cpuPercent: 1.5, memoryBytes: 8192 })], {
    truncated: true,
    issue: { source: 'processes', code: 'PERMISSION_DENIED', affectedCount: 1 },
  });
  const partialData: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: baseTime,
    processes: recordProcesses(emptyProcesses, partialSnap),
  };
  const partialMarkup = renderToStaticMarkup(<ProcessesPanel data={partialData} />);
  expect(partialMarkup).toContain('>Partial</span>');
  expect(partialMarkup).toContain('Process list reached the read cap.');
  expect(partialMarkup).toContain('systemd');

  const staleData: MonitorData = {
    ...partialData,
    now: baseTime + 15_000,
  };
  expect(processesSampleIsStale(staleData)).toBe(true);
  const staleMarkup = renderToStaticMarkup(<ProcessesPanel data={staleData} />);
  expect(staleMarkup).toContain('>Stale</span>');
  expect(staleMarkup).toContain('Last sample 08:00:00 UTC');
  expect(staleMarkup).toContain('systemd');
});

test('ProcessesPanel memo comparator ignores unrelated telemetry updates and wakes on process or staleness transitions', () => {
  expect((ProcessesPanel as unknown as { compare?: unknown }).compare).toBe(areProcessesPanelPropsEqual);
  const t0 = '2026-04-16T08:00:00.000Z';
  const baseTime = Date.parse(t0);
  const processes = recordProcesses(
    emptyProcesses,
    makeProcessSnapshot(t0, [makeProcess(7, 'bash', { cpuPercent: 0.5, memoryBytes: 4096 })]),
  );
  const base: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: baseTime,
    processes,
  };

  expect(
    areProcessesPanelPropsEqual(
      { data: base },
      { data: { ...base, now: baseTime + 2_000, cpu: { sampledAt: t0, reading: { status: 'ready', usagePercent: 55, intervalMs: 1_000, issue: null } } } },
    ),
  ).toBe(true);

  expect(
    areProcessesPanelPropsEqual(
      { data: base },
      { data: { ...base, active: false } },
    ),
  ).toBe(false);

  expect(
    areProcessesPanelPropsEqual(
      { data: base },
      { data: { ...base, now: baseTime + 15_000 } },
    ),
  ).toBe(false);

  expect(
    areProcessesPanelPropsEqual(
      { data: base },
      {
        data: {
          ...base,
          processes: recordProcesses(
            processes,
            makeProcessSnapshot('2026-04-16T08:00:02.000Z', [makeProcess(7, 'bash', { cpuPercent: 1.2, memoryBytes: 4096 })]),
          ),
        },
      },
    ),
  ).toBe(false);
});

for (const interval of [1_000, 5_000, 10_000] as const) {
  test(`continuous mode (${interval}ms) keeps processesSelected while hidden only when armed, clears on deselect/exit, and drops stale buffered samples`, async () => {
    const time = timer();
    const client = new QueryClient();
    const actions: boolean[] = [];
    const selections: boolean[] = [];
    const reads: Array<{ refresh: boolean; cursor: number | null }> = [];
    const samples: Array<{ sequence: number; snapshot: SystemSnapshot | null }> = [];

    const makeProcSnap = (sampledAt: string, pid: number, name: string): ProcessesSnapshot =>
      makeProcessSnapshot(sampledAt, [makeProcess(pid, name, { cpuPercent: 4.5, memoryBytes: 16 * 1024 ** 2 })]);

    const monitor = new SystemMonitor(
      client,
      async () => {
        throw new Error('Continuous mode should read from the native buffer.');
      },
      time,
      {
        configure: async (active) => {
          actions.push(active);
        },
        read: async (refresh, cursor) => {
          reads.push({ refresh, cursor });
          return samples.filter(({ sequence }) => cursor === null || sequence > cursor);
        },
        selectProcesses: async (selected) => {
          selections.push(selected);
        },
      },
    );
    const data = () => client.getQueryData<MonitorData>(systemMonitorKey)!;

    monitor.setPreferences('continuous', interval);
    monitor.setAttention('focused');
    await Promise.resolve();
    await Promise.resolve();
    expect(actions).toEqual([true]);
    expect(data().cadence).toBe(`Continuous · ${interval / 1_000}s`);

    // While Processes is unselected, hiding never arms or emits processesSelected.
    samples.push({
      sequence: 1,
      snapshot: {
        ...makeSnap(new Date(time.now()).toISOString(), cpu, memory),
        processes: makeProcSnap(new Date(time.now()).toISOString(), 10, 'pre-select-ignored'),
      },
    });
    await monitor.refresh();
    expect(selections).toEqual([]);
    expect(data().processes.verified).toBeNull();

    monitor.setAttention('hidden');
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([]);

    // Selecting while already hidden cannot arm Processes until visible (demand.armed stays false).
    monitor.setProcessesSelected(true);
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([]);
    monitor.setProcessesSelected(false);
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([]);

    monitor.setAttention('focused');
    await monitor.refresh();
    time.advance(interval);
    await monitor.refresh();

    // Arm Processes at t = start + interval; buffered sample older than selectedAt must be dropped by accept().
    const selectedAt = time.now();
    monitor.setProcessesSelected(true);
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([true]);

    const olderStamp = new Date(selectedAt - 1).toISOString();
    samples.push({
      sequence: 2,
      snapshot: {
        ...makeSnap(olderStamp, cpu, memory),
        processes: makeProcSnap(olderStamp, 11, 'stale-buffered'),
      },
    });
    await monitor.refresh();
    expect(data().processes.snapshot).toBeNull();
    expect(data().processes.verified).toBeNull();

    const initialStamp = new Date(selectedAt).toISOString();
    samples.push({
      sequence: 3,
      snapshot: {
        ...makeSnap(initialStamp, cpu, memory),
        processes: makeProcSnap(initialStamp, 12, 'live-worker'),
      },
    });
    await monitor.refresh();
    expect(data().processes.verified?.processes[0]?.name).toBe('live-worker');

    // Continuous keeps exact configured interval when unfocused (never stretched to 5s).
    monitor.setAttention('unfocused');
    expect(data().cadence).toBe(`Continuous · ${interval / 1_000}s`);
    const readsBeforeAdvance = reads.length;
    time.advance(interval - 1);
    expect(reads).toHaveLength(readsBeforeAdvance);
    time.advance(1);
    await monitor.refresh();
    expect(reads).toHaveLength(readsBeforeAdvance + 1);

    // Hiding while demand.armed === true keeps processesSelected true without calling selectProcesses(false).
    monitor.setAttention('hidden');
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([true]);
    expect(data().active).toBe(true);
    expect(data().cadence).toBe(`Continuous · ${interval / 1_000}s`);

    const readsWhileHidden = reads.length;
    time.advance(interval * 2);
    expect(reads).toHaveLength(readsWhileHidden);
    const hiddenStamp = new Date(time.now()).toISOString();
    samples.push({
      sequence: 4,
      snapshot: {
        ...makeSnap(hiddenStamp, cpu, memory),
        processes: makeProcSnap(hiddenStamp, 13, 'hidden-sample-worker'),
      },
    });

    monitor.setAttention('focused');
    await monitor.refresh();
    expect(data().processes.verified?.processes[0]?.name).toBe('hidden-sample-worker');

    // Leaving Processes while hidden immediately clears processesSelected; re-entry drops older buffered samples.
    monitor.setAttention('hidden');
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    monitor.setProcessesSelected(false);
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([true, false]);

    time.advance(interval);
    const deselectedStamp = new Date(time.now()).toISOString();
    samples.push({
      sequence: 5,
      snapshot: {
        ...makeSnap(deselectedStamp, cpu, memory),
        processes: makeProcSnap(deselectedStamp, 14, 'during-deselect-worker'),
      },
    });
    monitor.setAttention('focused');
    await monitor.refresh();
    expect(data().processes.verified?.processes[0]?.name).toBe('hidden-sample-worker');

    time.advance(interval);
    const reselectedAt = time.now();
    monitor.setProcessesSelected(true);
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([true, false, true]);

    const preReselectStamp = new Date(reselectedAt - 500).toISOString();
    const postReselectStamp = new Date(reselectedAt).toISOString();
    samples.push(
      {
        sequence: 6,
        snapshot: {
          ...makeSnap(preReselectStamp, cpu, memory),
          processes: makeProcSnap(preReselectStamp, 15, 'stale-pre-reselect'),
        },
      },
      {
        sequence: 7,
        snapshot: {
          ...makeSnap(postReselectStamp, cpu, memory),
          processes: makeProcSnap(postReselectStamp, 16, 'fresh-reselect'),
        },
      },
    );
    await monitor.refresh();
    expect(data().processes.verified?.processes[0]?.name).toBe('fresh-reselect');

    // setRequested(false) while hidden immediately clears processesSelected and stops Continuous monitoring.
    monitor.setAttention('hidden');
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    monitor.setRequested(false);
    for (let tick = 0; tick < 4; tick++) await Promise.resolve();
    expect(selections).toEqual([true, false, true, false]);
    expect(actions).toEqual([true, false]);
    expect(data().cadence).toBe('Paused');
    expect(data().active).toBe(false);
    expect(time.pending()).toBe(0);
    client.clear();
  });
}

test('large process inventories (1,000 and 4,096 rows) filter, sort with ascending-PID tie-breaks, paginate, select, and memoize cleanly', () => {
  const buildLargeList = (count: number, stride: number): SystemProcess[] => {
    const rows = Array.from({ length: count }, (_, index) => {
      const permuted = (index * stride) % count;
      const pid = 20_000 + permuted;
      const cpuStatus: SystemProcess['cpuStatus'] =
        index === count - 1
          ? 'unavailable'
          : index === count - 2
            ? 'initializing'
            : 'ready';
      const cpuPercent =
        cpuStatus === 'ready'
          ? index === count - 3
            ? 0
            : Number((((permuted * 7) % 900) / 10 + 0.1).toFixed(1))
          : null;
      return makeProcess(pid, `proc-${String(count - 1 - permuted).padStart(4, '0')}`, {
        id: `${pid}:1000`,
        cpuStatus,
        cpuPercent,
        cpuIssue: cpuStatus === 'unavailable' ? 'PERMISSION_DENIED' : null,
        memoryBytes: ((permuted * 13) % count + 1) * 1024 * 1024,
      });
    });

    // Inject explicit primary-key ties across cpu, memory, and name (exact + case-insensitive) with reversed PIDs.
    rows[0] = makeProcess(950, 'Alpha-tie', {
      id: '950:1000',
      cpuPercent: 55.5,
      memoryBytes: 512 * 1024 * 1024,
    });
    rows[1] = makeProcess(450, 'alpha-tie', {
      id: '450:1000',
      cpuPercent: 55.5,
      memoryBytes: 512 * 1024 * 1024,
    });
    rows[2] = makeProcess(960, 'tie-exact', {
      id: '960:1000',
      cpuPercent: 33.3,
      memoryBytes: 256 * 1024 * 1024,
    });
    rows[3] = makeProcess(460, 'tie-exact', {
      id: '460:1000',
      cpuPercent: 33.3,
      memoryBytes: 256 * 1024 * 1024,
    });
    return rows;
  };

  const sampledAt = '2026-04-16T08:00:00.000Z';
  const baseTime = Date.parse(sampledAt);

  // 1,000-row validation.
  const rows1000 = buildLargeList(1_000, 1009);
  expect(filterProcesses(rows1000, '   ')).toHaveLength(1_000);
  expect(filterProcesses(rows1000, 'alpha-tie').map((item) => item.pid)).toEqual([950, 450]);
  expect(filterProcesses(rows1000, '20042').map((item) => item.pid)).toEqual([20_042]);

  const sorted1000CpuDesc = sortProcesses(rows1000, { field: 'cpu', direction: 'desc' });
  expect(sorted1000CpuDesc).toHaveLength(1_000);
  expect(sorted1000CpuDesc.slice(-3).map((item) => item.cpuStatus)).toEqual(['ready', 'initializing', 'unavailable']);
  expect(sorted1000CpuDesc[sorted1000CpuDesc.length - 3]?.cpuPercent).toBe(0);
  expect(
    sorted1000CpuDesc.filter((item) => item.pid === 460 || item.pid === 960).map((item) => item.pid),
  ).toEqual([460, 960]);

  const sorted1000CpuAsc = sortProcesses(rows1000, { field: 'cpu', direction: 'asc' });
  expect(sorted1000CpuAsc[0]?.cpuPercent).toBe(0);
  expect(sorted1000CpuAsc.slice(-2).map((item) => item.cpuStatus)).toEqual(['initializing', 'unavailable']);
  expect(
    sorted1000CpuAsc.filter((item) => item.pid === 460 || item.pid === 960).map((item) => item.pid),
  ).toEqual([460, 960]);

  const sorted1000MemoryDesc = sortProcesses(rows1000, { field: 'memory', direction: 'desc' });
  expect(
    sorted1000MemoryDesc.filter((item) => item.pid === 450 || item.pid === 950).map((item) => item.pid),
  ).toEqual([450, 950]);
  expect(sorted1000MemoryDesc[0]!.memoryBytes >= sorted1000MemoryDesc[999]!.memoryBytes).toBe(true);

  const sorted1000NameAsc = sortProcesses(rows1000, { field: 'name', direction: 'asc' });
  expect(
    sorted1000NameAsc.filter((item) => item.pid === 460 || item.pid === 960).map((item) => item.pid),
  ).toEqual([460, 960]);
  expect(
    sorted1000NameAsc.filter((item) => item.pid === 450 || item.pid === 950).map((item) => item.name),
  ).toEqual(['alpha-tie', 'Alpha-tie']);

  const sorted1000PidAsc = sortProcesses(rows1000, { field: 'pid', direction: 'asc' });
  expect(sorted1000PidAsc[0]?.pid).toBe(450);
  expect(sorted1000PidAsc[sorted1000PidAsc.length - 1]?.pid).toBe(20_999);

  const last1000 = sorted1000CpuDesc[999]!;
  const resolved1000 = resolveProcessSelection(
    { id: last1000.id, pid: last1000.pid, name: last1000.name },
    rows1000,
    true,
    sorted1000CpuDesc,
    0,
    PROCESS_PAGE_SIZE,
  );
  expect(resolved1000.status).toBe('active');
  expect(resolved1000.targetPage).toBe(9);

  const data1000: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: baseTime,
    processes: recordProcesses(emptyProcesses, makeProcessSnapshot(sampledAt, rows1000)),
  };
  const markup1000Page1 = renderToStaticMarkup(<ProcessesPanel data={data1000} />);
  expect(markup1000Page1).toContain('1000 processes');
  expect(markup1000Page1).toContain('Page 1 of 10');
  expect(markup1000Page1.match(/data-table-row-button="true"/g)?.length).toBe(100);
  const markup1000Page10 = renderToStaticMarkup(<ProcessesPanel data={data1000} initialPage={9} />);
  expect(markup1000Page10).toContain('Page 10 of 10');
  expect(markup1000Page10.match(/data-table-row-button="true"/g)?.length).toBe(100);

  // 4,096-row validation.
  const rows4096 = buildLargeList(4_096, 1009);
  expect(filterProcesses(rows4096, '   ')).toHaveLength(4_096);
  expect(filterProcesses(rows4096, 'tie-exact').map((item) => item.pid)).toEqual([960, 460]);
  expect(filterProcesses(rows4096, '24090').map((item) => item.pid)).toEqual([24_090]);
  expect(filterProcesses(rows4096, 'nonexistent-process-name')).toHaveLength(0);

  for (const direction of ['desc', 'asc'] as const) {
    const byCpu = sortProcesses(rows4096, { field: 'cpu', direction });
    expect(byCpu).toHaveLength(4_096);
    expect(byCpu.slice(-2).map((item) => item.cpuStatus)).toEqual(['initializing', 'unavailable']);
    const readyRows = byCpu.slice(0, -2);
    expect(readyRows.every((item) => item.cpuStatus === 'ready' && item.cpuPercent !== null)).toBe(true);
    expect((direction === 'desc' ? readyRows[readyRows.length - 1] : readyRows[0])?.cpuPercent).toBe(0);
    for (let index = 1; index < readyRows.length; index++) {
      const prev = readyRows[index - 1]!.cpuPercent!;
      const curr = readyRows[index]!.cpuPercent!;
      expect(direction === 'asc' ? prev <= curr : prev >= curr).toBe(true);
    }
    expect(byCpu.filter((item) => item.pid === 450 || item.pid === 950).map((item) => item.pid)).toEqual([450, 950]);
    expect(byCpu.filter((item) => item.pid === 460 || item.pid === 960).map((item) => item.pid)).toEqual([460, 960]);

    const byMemory = sortProcesses(rows4096, { field: 'memory', direction });
    expect(byMemory).toHaveLength(4_096);
    expect(byMemory.filter((item) => item.pid === 450 || item.pid === 950).map((item) => item.pid)).toEqual([450, 950]);
    expect(byMemory.filter((item) => item.pid === 460 || item.pid === 960).map((item) => item.pid)).toEqual([460, 960]);
    for (let index = 1; index < byMemory.length; index++) {
      const prev = byMemory[index - 1]!;
      const curr = byMemory[index]!;
      const cmp = direction === 'asc' ? prev.memoryBytes <= curr.memoryBytes : prev.memoryBytes >= curr.memoryBytes;
      expect(cmp).toBe(true);
    }

    const byName = sortProcesses(rows4096, { field: 'name', direction });
    expect(byName).toHaveLength(4_096);
    expect(byName.filter((item) => item.pid === 460 || item.pid === 960).map((item) => item.pid)).toEqual([460, 960]);
    const alphaNames = byName.filter((item) => item.pid === 450 || item.pid === 950).map((item) => item.name);
    expect(alphaNames).toEqual(direction === 'asc' ? ['alpha-tie', 'Alpha-tie'] : ['Alpha-tie', 'alpha-tie']);

    const byPid = sortProcesses(rows4096, { field: 'pid', direction });
    expect(byPid).toHaveLength(4_096);
    for (let index = 1; index < byPid.length; index++) {
      const prev = byPid[index - 1]!;
      const curr = byPid[index]!;
      expect(direction === 'asc' ? prev.pid < curr.pid : prev.pid > curr.pid).toBe(true);
    }
  }

  const sorted4096Default = sortProcesses(rows4096, defaultProcessSort);
  const page41Target = sorted4096Default[4_050]!;
  const targetSelection = { id: page41Target.id, pid: page41Target.pid, name: page41Target.name };

  const resolvedFromPage1 = resolveProcessSelection(
    targetSelection,
    rows4096,
    true,
    sorted4096Default,
    0,
    PROCESS_PAGE_SIZE,
  );
  expect(resolvedFromPage1.status).toBe('active');
  expect(resolvedFromPage1.targetPage).toBe(40);
  expect(resolvedFromPage1.tableSelectedId).toBe('');

  const resolvedOnPage41 = resolveProcessSelection(
    targetSelection,
    rows4096,
    true,
    sorted4096Default,
    40,
    PROCESS_PAGE_SIZE,
  );
  expect(resolvedOnPage41.status).toBe('active');
  expect(resolvedOnPage41.targetPage).toBe(40);
  expect(resolvedOnPage41.tableSelectedId).toBe(page41Target.id);

  const resolvedFilteredOut = resolveProcessSelection(
    targetSelection,
    rows4096,
    true,
    filterProcesses(rows4096, 'Alpha-tie'),
    0,
    PROCESS_PAGE_SIZE,
  );
  expect(resolvedFilteredOut.status).toBe('active');
  expect(resolvedFilteredOut.filteredOut).toBe(true);
  expect(resolvedFilteredOut.targetPage).toBeNull();
  expect(resolvedFilteredOut.tableSelectedId).toBe('');

  const procData4096 = recordProcesses(emptyProcesses, makeProcessSnapshot(sampledAt, rows4096));
  const data4096: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: baseTime,
    processes: procData4096,
  };

  const page1Markup = renderToStaticMarkup(<ProcessesPanel data={data4096} />);
  expect(page1Markup).toContain('4096 processes');
  expect(page1Markup).toContain('Page 1 of 41');
  const page1Buttons = page1Markup.match(/data-table-row-button="true"/g)?.length ?? 0;
  expect(page1Buttons).toBe(100);
  expect(page1Buttons).toBeLessThanOrEqual(PROCESS_PAGE_SIZE);

  const page41Markup = renderToStaticMarkup(<ProcessesPanel data={data4096} initialPage={40} />);
  expect(page41Markup).toContain('Page 41 of 41');
  const page41Buttons = page41Markup.match(/data-table-row-button="true"/g)?.length ?? 0;
  expect(page41Buttons).toBe(96);
  expect(page41Buttons).toBeLessThanOrEqual(PROCESS_PAGE_SIZE);

  const clampedPageMarkup = renderToStaticMarkup(<ProcessesPanel data={data4096} initialPage={99} />);
  expect(clampedPageMarkup).toContain('Page 41 of 41');
  expect(clampedPageMarkup.match(/data-table-row-button="true"/g)?.length).toBe(96);

  const jump41Markup = renderToStaticMarkup(
    <ProcessesPanel data={data4096} initialPage={0} initialSelection={targetSelection} />,
  );
  expect(jump41Markup).toContain('Show page 41');
  expect(jump41Markup).toContain('Clear');
  expect(jump41Markup).not.toContain('data-selected="true"');

  // Memo comparator ignores unrelated 4,096-row-external updates and wakes on active/staleness/snapshot changes.
  expect(
    areProcessesPanelPropsEqual(
      { data: data4096 },
      {
        data: {
          ...data4096,
          now: baseTime + 2_000,
          cpu: { sampledAt, reading: { status: 'ready', usagePercent: 64.2, intervalMs: 1_000, issue: null } },
        },
      },
    ),
  ).toBe(true);
  expect(areProcessesPanelPropsEqual({ data: data4096 }, { data: { ...data4096, active: false } })).toBe(false);
  expect(areProcessesPanelPropsEqual({ data: data4096 }, { data: { ...data4096, now: baseTime + 15_000 } })).toBe(false);
  expect(
    areProcessesPanelPropsEqual(
      { data: data4096 },
      {
        data: {
          ...data4096,
          processes: recordProcesses(procData4096, makeProcessSnapshot('2026-04-16T08:00:02.000Z', rows4096)),
        },
      },
    ),
  ).toBe(false);
});

test('Selected process bar handles plain exit without PID reuse, pending, stale, and CPU Unknown states', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const baseTime = Date.parse(t0);
  const deniedRow = makeProcess(777, 'restricted-worker', {
    id: '777:4200',
    cpuStatus: 'unavailable',
    cpuPercent: null,
    cpuIssue: 'PERMISSION_DENIED',
    memoryBytes: 32 * 1024 * 1024,
  });
  const siblingRow = makeProcess(778, 'sibling-worker', {
    id: '778:4300',
    cpuPercent: 5.0,
    memoryBytes: 16 * 1024 * 1024,
  });
  const target = { id: deniedRow.id, pid: deniedRow.pid, name: deniedRow.name };

  // Pending selected bar before any verified processes snapshot exists.
  expect(resolveProcessSelection(target, [], false, [], 0, PROCESS_PAGE_SIZE)).toEqual({
    status: 'pending',
    process: null,
    tableSelectedId: '',
    targetPage: null,
    filteredOut: false,
    reusedPidProcess: null,
  });
  const pendingMarkup = renderToStaticMarkup(
    <ProcessesPanel data={{ ...emptyMonitor, active: true, now: baseTime }} initialSelection={target} />,
  );
  expect(pendingMarkup).toContain('aria-label="Selected process"');
  expect(pendingMarkup).toContain('>Selected</span>');
  expect(pendingMarkup).toContain('<strong>restricted-worker</strong>');
  expect(pendingMarkup).toContain('PID 777 · Waiting for sample');
  expect(pendingMarkup).toContain('>Clear</button>');
  expect(pendingMarkup).not.toContain('data-exited="true"');
  expect(pendingMarkup).not.toContain('data-stale="true"');

  // Active CPU Unknown cell tooltip + Selected process bar reading.
  const activeData: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: baseTime,
    processes: recordProcesses(emptyProcesses, makeProcessSnapshot(t0, [deniedRow, siblingRow])),
  };
  const unknownMarkup = renderToStaticMarkup(<ProcessesPanel data={activeData} initialSelection={target} />);
  expect(unknownMarkup).toContain('title="Permission denied.">Unknown</span>');
  expect(unknownMarkup).toContain('PID 777 · CPU Unknown · RAM 32.0 MiB');
  expect(unknownMarkup).toContain('>Selected</span>');

  // Stale selected bar (> 12s age).
  const staleData: MonitorData = { ...activeData, now: baseTime + 15_000 };
  const staleMarkup = renderToStaticMarkup(<ProcessesPanel data={staleData} initialSelection={target} />);
  const staleBar = staleMarkup.match(/<section class="processes-selected-bar"[\s\S]*?<\/section>/)?.[0] ?? '';
  expect(staleBar).toContain('data-stale="true"');
  expect(staleBar).toContain('>Stale</span>');
  expect(staleBar).toContain('<strong>restricted-worker</strong>');
  expect(staleBar).toContain('>Clear</button>');

  // Plain exit without PID reuse (reusedPidProcess === null).
  const resolvedPlainExit = resolveProcessSelection(target, [siblingRow], true, [siblingRow], 0, PROCESS_PAGE_SIZE);
  expect(resolvedPlainExit).toEqual({
    status: 'exited',
    process: null,
    tableSelectedId: '',
    targetPage: null,
    filteredOut: false,
    reusedPidProcess: null,
  });
  const plainExitedData: MonitorData = {
    ...emptyMonitor,
    active: true,
    now: baseTime + 2_000,
    processes: recordProcesses(activeData.processes, makeProcessSnapshot('2026-04-16T08:00:02.000Z', [siblingRow])),
  };
  const plainExitedMarkup = renderToStaticMarkup(
    <ProcessesPanel data={plainExitedData} initialSelection={target} />,
  );
  expect(plainExitedMarkup).toContain('data-exited="true"');
  expect(plainExitedMarkup).toContain('>Exited</span>');
  expect(plainExitedMarkup).toContain('Process restricted-worker (PID 777) exited.');
  expect(plainExitedMarkup).not.toContain('is now assigned to');
  expect(plainExitedMarkup).toContain('>Dismiss</button>');
  expect(plainExitedMarkup).not.toContain('data-selected="true"');
});

test('ProcessesPanel retains stale inventory on unavailable PERMISSION_DENIED and recovers back to Live', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const t1 = '2026-04-16T08:00:02.000Z';
  const t2 = '2026-04-16T08:00:04.000Z';
  const row = makeProcess(404, 'dev-server', { id: '404:1200', cpuPercent: 7.2, memoryBytes: 48 * 1024 ** 2 });
  const selection = { id: row.id, pid: row.pid, name: row.name };

  const liveState = recordProcesses(emptyProcesses, makeProcessSnapshot(t0, [row]));
  const liveMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t0), processes: liveState }}
      initialSelection={selection}
    />,
  );
  expect(liveMarkup).toContain('>Live</span>');
  expect(liveMarkup).toContain('Sampled 08:00:00 UTC');
  expect(liveMarkup).toContain('dev-server');

  const retainedState = recordProcesses(
    liveState,
    makeProcessSnapshot(t1, null, {
      status: 'unavailable',
      issue: { source: 'processes', code: 'PERMISSION_DENIED', affectedCount: 1 },
    }),
  );
  const staleRetainedMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t1), processes: retainedState }}
      initialSelection={selection}
    />,
  );
  expect(staleRetainedMarkup).toContain('>Stale</span>');
  expect(staleRetainedMarkup).not.toContain('>Live</span>');
  expect(staleRetainedMarkup).toContain('Last sample 08:00:00 UTC');
  expect(staleRetainedMarkup).toContain(`dateTime="${t0}"`);
  expect(staleRetainedMarkup).toContain('>Permission denied.</p>');
  expect(staleRetainedMarkup).toContain('dev-server');
  expect(staleRetainedMarkup).toContain('data-stale="true"');
  expect(staleRetainedMarkup).not.toContain('Process list unavailable');

  const recoveredRow = makeProcess(404, 'dev-server', { id: '404:1200', cpuPercent: 9.8, memoryBytes: 50 * 1024 ** 2 });
  const recoveredState = recordProcesses(retainedState, makeProcessSnapshot(t2, [recoveredRow]));
  const recoveredMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t2), processes: recoveredState }}
      initialSelection={selection}
    />,
  );
  expect(recoveredMarkup).toContain('>Live</span>');
  expect(recoveredMarkup).toContain('Sampled 08:00:04 UTC');
  expect(recoveredMarkup).toContain(`dateTime="${t2}"`);
  expect(recoveredMarkup).not.toContain('>Stale</span>');
  expect(recoveredMarkup).not.toContain('Last sample');
  expect(recoveredMarkup).not.toContain('Permission denied.');
  expect(recoveredMarkup).not.toContain('data-stale="true"');
  expect(recoveredMarkup).toContain('9.8%');
});

test('ProcessesPanel renders truncated read caps, Process CPU counters reset, initial Permission denied detail, and empty inventory accurately', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const baseTime = Date.parse(t0);
  const sampleRow = makeProcess(12, 'init-child', { cpuPercent: 1.0, memoryBytes: 4 * 1024 ** 2 });

  const limitMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{
        ...emptyMonitor,
        active: true,
        now: baseTime,
        processes: recordProcesses(
          emptyProcesses,
          makeProcessSnapshot(t0, [sampleRow], {
            truncated: true,
            issue: { source: 'processes', code: 'LIMIT_REACHED', affectedCount: 5 },
          }),
        ),
      }}
    />,
  );
  expect(limitMarkup).toContain('>Partial</span>');
  expect(limitMarkup).toContain('Kernel data exceeded the read limit. Process list reached the read cap.');

  const truncatedOnlyMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{
        ...emptyMonitor,
        active: true,
        now: baseTime,
        processes: recordProcesses(
          emptyProcesses,
          makeProcessSnapshot(t0, [sampleRow], { truncated: true, issue: null }),
        ),
      }}
    />,
  );
  expect(truncatedOnlyMarkup).toContain('>Partial</span>');
  expect(truncatedOnlyMarkup).toContain('Process list reached the read cap; some processes may be omitted.');

  const countersResetMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{
        ...emptyMonitor,
        active: true,
        now: baseTime,
        processes: recordProcesses(
          emptyProcesses,
          makeProcessSnapshot(t0, null, {
            status: 'unavailable',
            issue: { source: 'processes', code: 'COUNTERS_RESET', affectedCount: 1 },
          }),
        ),
      }}
    />,
  );
  expect(countersResetMarkup).toContain('>Unavailable</span>');
  expect(countersResetMarkup).toContain('Process list unavailable');
  expect(countersResetMarkup).toContain('Process CPU counters reset.');

  const initialDeniedMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{
        ...emptyMonitor,
        active: true,
        now: baseTime,
        processes: recordProcesses(
          emptyProcesses,
          makeProcessSnapshot(t0, null, {
            status: 'unavailable',
            issue: { source: 'processes', code: 'PERMISSION_DENIED', affectedCount: 1 },
          }),
        ),
      }}
    />,
  );
  expect(initialDeniedMarkup).toContain('Process list unavailable');
  expect(initialDeniedMarkup).toContain('Permission denied.');

  const emptyReadyMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{
        ...emptyMonitor,
        active: true,
        now: baseTime,
        processes: recordProcesses(emptyProcesses, makeProcessSnapshot(t0, [])),
      }}
    />,
  );
  expect(emptyReadyMarkup).toContain('0 processes');
  expect(emptyReadyMarkup).toContain('No processes reported');
});

test('ProcessesPanel escapes HTML-looking and sanitized bidi names and gates Selected process actions by lifecycle state', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const t1 = '2026-04-16T08:00:02.000Z';
  const htmlName = '<img src=x>';
  const bidiName = 'my ) \\u{202e}worker';

  const htmlProc = makeProcess(801, htmlName, { id: '801:1000', cpuPercent: 6.4, memoryBytes: 12 * 1024 ** 2 });
  const bidiProc = makeProcess(802, bidiName, { id: '802:1000', cpuPercent: 3.2, memoryBytes: 8 * 1024 ** 2 });
  const initialState = recordProcesses(emptyProcesses, makeProcessSnapshot(t0, [htmlProc, bidiProc]));

  const unselectedMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t0), processes: initialState }}
    />,
  );
  const unselectedTable = unselectedMarkup.match(/<tbody>[\s\S]*?<\/tbody>/)?.[0] ?? '';
  expect(unselectedTable).not.toContain('End process');
  expect(unselectedTable).not.toContain('Force kill');
  expect(unselectedMarkup).not.toContain('aria-label="Selected process"');
  expect(unselectedMarkup).not.toContain('style=');

  const activeHtmlMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t0), processes: initialState }}
      initialSelection={{ id: htmlProc.id, pid: htmlProc.pid, name: htmlProc.name }}
    />,
  );
  expect(activeHtmlMarkup).not.toContain('<img');
  expect(activeHtmlMarkup).toContain('title="&lt;img src=x&gt;"');
  expect(activeHtmlMarkup).toContain('&lt;img src=x&gt;');
  expect(activeHtmlMarkup).toContain('my ) \\u{202e}worker');
  expect(activeHtmlMarkup).not.toContain('\u202e');
  expect(activeHtmlMarkup).not.toContain('style=');

  const activeBidiMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t0), processes: initialState }}
      initialSelection={{ id: bidiProc.id, pid: bidiProc.pid, name: bidiProc.name }}
    />,
  );
  const activeBar = activeBidiMarkup.match(/<section class="processes-selected-bar"[\s\S]*?<\/section>/)?.[0] ?? '';
  expect(activeBar).toContain('<strong>my ) \\u{202e}worker</strong>');
  expect(activeBar).not.toContain('\u202e');

  // Exited Selected process bar (both plain exit and PID reuse) safely escapes names and exposes only Dismiss.
  const plainExitedState = recordProcesses(initialState, makeProcessSnapshot(t1, [htmlProc]));
  const plainExitedMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t1), processes: plainExitedState }}
      initialSelection={{ id: bidiProc.id, pid: bidiProc.pid, name: bidiProc.name }}
    />,
  );
  const plainExitedBar = plainExitedMarkup.match(/<section class="processes-selected-bar"[\s\S]*?<\/section>/)?.[0] ?? '';
  expect(plainExitedBar).toContain('Process my ) \\u{202e}worker (PID 802) exited.');
  expect(plainExitedBar).not.toContain('is now assigned to');
  expect(plainExitedBar).not.toContain('\u202e');

  const reusedHtmlProc = makeProcess(802, htmlName, { id: '802:9999', cpuPercent: 1.0, memoryBytes: 4 * 1024 ** 2 });
  const exitedState = recordProcesses(initialState, makeProcessSnapshot(t1, [reusedHtmlProc]));
  const exitedMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t1), processes: exitedState }}
      initialSelection={{ id: bidiProc.id, pid: bidiProc.pid, name: bidiProc.name }}
    />,
  );
  const exitedBar = exitedMarkup.match(/<section class="processes-selected-bar"[\s\S]*?<\/section>/)?.[0] ?? '';
  expect(exitedBar).toContain('Process my ) \\u{202e}worker (PID 802) exited.');
  expect(exitedBar).toContain('PID 802 is now assigned to &lt;img src=x&gt;.');
  expect(exitedBar).not.toContain('<img');
  expect(exitedBar).not.toContain('\u202e');

  for (const bar of [
    activeHtmlMarkup.match(/<section class="processes-selected-bar"[\s\S]*?<\/section>/)?.[0] ?? '',
    activeBar,
  ]) {
    expect(bar).not.toContain('style=');
    const buttons = [...bar.matchAll(/<button[^>]*>([^<]+)<\/button>/g)].map((match) => match[1]);
    expect(buttons).toEqual(['End process', 'Force kill', 'Clear']);
    expect(bar).toContain('class="button secondary-button process-bar-button">End process</button>');
    expect(bar).toContain('class="button secondary-button process-bar-button process-kill-button">Force kill</button>');
  }

  for (const bar of [plainExitedBar, exitedBar]) {
    expect(bar).not.toContain('style=');
    expect(bar).not.toContain('End process');
    expect(bar).not.toContain('Force kill');
    const buttons = [...bar.matchAll(/<button[^>]*>([^<]+)<\/button>/g)].map((match) => match[1]);
    expect(buttons).toEqual(['Dismiss']);
  }
});

test('ProcessesPanel renders right-click context menu via CSS buckets without inline styles and dismisses on target exit', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const t1 = '2026-04-16T08:00:02.000Z';
  const worker = makeProcess(512, 'dev-worker', { id: '512:900', cpuPercent: 12.5, memoryBytes: 40 * 1024 ** 2 });
  const sibling = makeProcess(513, 'idle-sibling', { id: '513:900', cpuPercent: 0.0, memoryBytes: 8 * 1024 ** 2 });
  const activeState = recordProcesses(emptyProcesses, makeProcessSnapshot(t0, [worker, sibling]));
  const exitedState = recordProcesses(activeState, makeProcessSnapshot(t1, [sibling]));
  const target = { id: worker.id, pid: worker.pid, name: worker.name };

  expect(computeContextMenuBuckets(0, 0, { left: 0, top: 0, width: 800, height: 500 })).toEqual({
    xBucket: 0,
    yBucket: 0,
  });
  expect(computeContextMenuBuckets(799, 499, { left: 0, top: 0, width: 800, height: 500 })).toEqual({
    xBucket: 7,
    yBucket: 9,
  });
  expect(computeContextMenuBuckets(-50, 999, { left: 100, top: 50, width: 400, height: 300 })).toEqual({
    xBucket: 0,
    yBucket: 9,
  });
  expect(computeContextMenuBuckets(999, -20, { left: 100, top: 50, width: 400, height: 300 })).toEqual({
    xBucket: 7,
    yBucket: 0,
  });
  expect(computeContextMenuBuckets(100, 100, null)).toEqual({ xBucket: 0, yBucket: 0 });
  expect(computeContextMenuBuckets(100, 100, { left: 0, top: 0, width: 0, height: 0 })).toEqual({
    xBucket: 0,
    yBucket: 0,
  });

  const menuState: ProcessContextMenuState = { target, xBucket: 7, yBucket: 9 };
  const menuMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t0), processes: activeState }}
      initialContextMenu={menuState}
    />,
  );
  expect(menuMarkup).not.toContain('style=');
  expect(menuMarkup).toContain('class="process-context-menu"');
  expect(menuMarkup).toContain('role="menu"');
  expect(menuMarkup).toContain('aria-label="Actions for dev-worker (PID 512)"');
  expect(menuMarkup).toContain('data-x="7"');
  expect(menuMarkup).toContain('data-y="9"');
  expect(menuMarkup.indexOf('role="menu"')).toBeGreaterThan(menuMarkup.indexOf('</table>'));
  expect(menuMarkup).toContain('class="process-context-header"');
  expect(menuMarkup).toContain('PID 512');
  expect(menuMarkup).toContain('role="menuitem" class="process-context-item">End process</button>');
  expect(menuMarkup).toContain('role="menuitem" class="process-context-item" data-tone="danger">Force kill</button>');
  expect(menuMarkup).toContain('role="menuitem" class="process-context-item">Clear</button>');

  // Target exit suppresses the context menu and renders the Exited bar with Dismiss only.
  const exitedMenuMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t1), processes: exitedState }}
      initialSelection={target}
      initialContextMenu={menuState}
    />,
  );
  expect(exitedMenuMarkup).not.toContain('role="menu"');
  expect(exitedMenuMarkup).toContain('data-exited="true"');
  expect(exitedMenuMarkup).toContain('>Dismiss</button>');
  expect(exitedMenuMarkup).not.toContain('End process');
  expect(exitedMenuMarkup).not.toContain('Force kill');

  // DataTable keeps 100% static markup compatibility with and without onRowContextMenu, and invokes row handler.
  const demoRow = { id: '1', name: 'one' };
  const plainTable = renderToStaticMarkup(
    <DataTable
      label="Demo"
      columns={[{ id: 'name', label: 'Name', render: (row: { id: string; name: string }) => row.name }]}
      rows={[demoRow]}
      getRowId={(row) => row.id}
    />,
  );
  const contextCalls: Array<{ row: typeof demoRow; event: unknown }> = [];
  const contextHandler = (row: typeof demoRow, event: unknown) => {
    contextCalls.push({ row, event });
  };
  const contextTable = renderToStaticMarkup(
    <DataTable
      label="Demo"
      columns={[{ id: 'name', label: 'Name', render: (row: { id: string; name: string }) => row.name }]}
      rows={[demoRow]}
      getRowId={(row) => row.id}
      onRowContextMenu={contextHandler}
    />,
  );
  expect(contextTable).toBe(plainTable);
  const tableEl = DataTable({
    label: 'Demo',
    columns: [{ id: 'name', label: 'Name', render: (row: { id: string; name: string }) => row.name }],
    rows: [demoRow],
    getRowId: (row) => row.id,
    onRowContextMenu: contextHandler,
  });
  const tbodyEl = (tableEl.props as { children: [unknown, { props: { children: Array<{ props: { onContextMenu?: (event: unknown) => void } }> } }] }).children[1];
  const fakeEvent = { type: 'contextmenu' };
  tbodyEl.props.children[0]?.props.onContextMenu?.(fakeEvent);
  expect(contextCalls).toEqual([{ row: demoRow, event: fakeEvent }]);
});

test('app.css defines all process context menu data-x and data-y placement rules', async () => {
  const css = await Bun.file(new URL('../src/styles/app.css', import.meta.url)).text();
  expect(css).toContain('.processes-panel {\n  position: relative;');
  expect(css).toContain('.process-kill-button:not(:disabled):hover');
  expect(css).toContain('.processes-action-feedback[data-tone=\'warning\']');
  expect(css).toContain('.processes-action-feedback[data-tone=\'danger\']');
  for (let x = 0; x <= 7; x += 1) {
    expect(css).toContain(`.process-context-menu[data-x='${x}']`);
  }
  for (let y = 0; y <= 9; y += 1) {
    expect(css).toContain(`.process-context-menu[data-y='${y}']`);
  }
});

test('ProcessesPanel renders actionNotice feedback across active and exited states and respects target scoping', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const t1 = '2026-04-16T08:00:02.000Z';
  const worker = makeProcess(610, 'api-worker', { id: '610:1200', cpuPercent: 4.1, memoryBytes: 20 * 1024 ** 2 });
  const sibling = makeProcess(611, 'other-worker', { id: '611:1200', cpuPercent: 0.4, memoryBytes: 6 * 1024 ** 2 });
  const activeState = recordProcesses(emptyProcesses, makeProcessSnapshot(t0, [worker, sibling]));
  const exitedState = recordProcesses(activeState, makeProcessSnapshot(t1, [sibling]));
  const target = { id: worker.id, pid: worker.pid, name: worker.name };

  const notices: Array<{ label: string; notice: ProcessActionNotice; role: 'status' | 'alert'; exited?: boolean }> = [
    {
      label: 'sent',
      notice: { targetId: target.id, tone: 'neutral', message: 'Sent SIGTERM to api-worker (PID 610).' },
      role: 'status',
      exited: true,
    },
    {
      label: 'alreadyExited',
      notice: { targetId: target.id, tone: 'warning', message: 'api-worker (PID 610) had already exited.' },
      role: 'status',
      exited: true,
    },
    {
      label: 'cancelled',
      notice: { targetId: target.id, tone: 'neutral', message: 'Process action cancelled.' },
      role: 'status',
    },
    {
      label: 'danger',
      notice: {
        targetId: target.id,
        tone: 'danger',
        message: 'Process belongs to managed service "api" in project "web". Stop it from Services instead.',
      },
      role: 'alert',
    },
    {
      label: 'warning',
      notice: { targetId: target.id, tone: 'warning', message: 'api-worker (PID 610) had already exited.' },
      role: 'status',
    },
  ];

  for (const item of notices) {
    const markup = renderToStaticMarkup(
      <ProcessesPanel
        data={{
          ...emptyMonitor,
          active: true,
          now: Date.parse(item.exited ? t1 : t0),
          processes: item.exited ? exitedState : activeState,
        }}
        initialSelection={target}
        initialActionNotice={item.notice}
      />,
    );
    const bar = markup.match(/<section class="processes-selected-bar"[\s\S]*?<\/section>/)?.[0] ?? '';
    expect(bar).not.toContain('style=');
    expect(bar).toContain(
      `role="${item.role}" class="processes-action-feedback selectable" data-tone="${item.notice.tone}"`,
    );
    expect(bar).toContain(item.notice.message.replaceAll('"', '&quot;'));
    if (item.exited) {
      expect(bar).toContain('data-exited="true"');
      expect(bar).toContain('>Dismiss</button>');
      expect(bar).not.toContain('End process');
    }
  }

  // Action notice for a different target ID never leaks into the selected bar.
  const otherMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t0), processes: activeState }}
      initialSelection={{ id: sibling.id, pid: sibling.pid, name: sibling.name }}
      initialActionNotice={notices[0]!.notice}
    />,
  );
  expect(otherMarkup).not.toContain('processes-action-feedback');
  expect(otherMarkup).not.toContain('Sent SIGTERM');

  // Memo comparator wakes on S5.2 optional props changes.
  const baseData: MonitorData = { ...emptyMonitor, active: true, now: Date.parse(t0), processes: activeState };
  const refresh = async () => {};
  expect(areProcessesPanelPropsEqual({ data: baseData, onRefresh: refresh }, { data: baseData, onRefresh: refresh })).toBe(true);
  expect(areProcessesPanelPropsEqual({ data: baseData, onRefresh: refresh }, { data: baseData, onRefresh: async () => {} })).toBe(false);
  expect(
    areProcessesPanelPropsEqual(
      { data: baseData, initialContextMenu: null },
      { data: baseData, initialContextMenu: { target, xBucket: 1, yBucket: 1 } },
    ),
  ).toBe(false);
  expect(
    areProcessesPanelPropsEqual(
      { data: baseData, initialActionNotice: null },
      { data: baseData, initialActionNotice: notices[0]!.notice },
    ),
  ).toBe(false);
});

test('executeProcessSignal handles outcomes, error normalization, and conditional onRefresh triggers', async () => {
  const target = { id: '4200:1000', pid: 4200, name: 'worker' };

  let refreshCount = 0;
  const onRefresh = async () => {
    refreshCount += 1;
  };

  const sentTerm = await executeProcessSignal(target, 'terminate', {
    signalFn: async (processId, action) => {
      expect(processId).toBe('4200:1000');
      expect(action).toBe('terminate');
      return { outcome: 'sent' };
    },
    onRefresh,
  });
  expect(sentTerm).toEqual({
    targetId: '4200:1000',
    tone: 'neutral',
    message: 'Sent SIGTERM to worker (PID 4200).',
  });
  expect(refreshCount).toBe(1);

  const sentKill = await executeProcessSignal(target, 'kill', {
    signalFn: async (processId, action) => {
      expect(processId).toBe('4200:1000');
      expect(action).toBe('kill');
      return { outcome: 'sent' };
    },
    onRefresh,
  });
  expect(sentKill).toEqual({
    targetId: '4200:1000',
    tone: 'neutral',
    message: 'Sent SIGKILL to worker (PID 4200).',
  });
  expect(refreshCount).toBe(2);

  // Windows native backend messages take precedence over POSIX fallback copy.
  const winClose = await executeProcessSignal(target, 'terminate', {
    signalFn: async () => ({
      outcome: 'sent',
      message: 'Sent close request (WM_CLOSE) to worker.exe (PID 4200).',
    }),
    onRefresh,
  });
  expect(winClose).toEqual({
    targetId: '4200:1000',
    tone: 'neutral',
    message: 'Sent close request (WM_CLOSE) to worker.exe (PID 4200).',
  });
  expect(refreshCount).toBe(3);

  const winTerminate = await executeProcessSignal(target, 'kill', {
    signalFn: async () => ({
      outcome: 'sent',
      message: 'Terminated worker.exe (PID 4200).',
    }),
    onRefresh,
  });
  expect(winTerminate).toEqual({
    targetId: '4200:1000',
    tone: 'neutral',
    message: 'Terminated worker.exe (PID 4200).',
  });
  expect(refreshCount).toBe(4);

  const exited = await executeProcessSignal(target, 'terminate', {
    signalFn: async () => ({ outcome: 'alreadyExited' }),
    onRefresh,
  });
  expect(exited).toEqual({
    targetId: '4200:1000',
    tone: 'warning',
    message: 'worker (PID 4200) had already exited.',
  });
  expect(refreshCount).toBe(5);

  const cancelled = await executeProcessSignal(target, 'kill', {
    signalFn: async () => ({ outcome: 'cancelled' }),
    onRefresh,
  });
  expect(cancelled).toEqual({
    targetId: '4200:1000',
    tone: 'neutral',
    message: 'Process action cancelled.',
  });
  expect(refreshCount).toBe(5);

  const permissionDenied = await executeProcessSignal(target, 'terminate', {
    signalFn: async () => {
      throw {
        code: 'PERMISSION_DENIED',
        message: 'Only processes owned by your user account can be signaled.',
        retryable: false,
      };
    },
    onRefresh,
  });
  expect(permissionDenied).toEqual({
    targetId: '4200:1000',
    tone: 'danger',
    message: 'Only processes owned by your user account can be signaled.',
  });
  expect(refreshCount).toBe(5);

  const serviceRunning = await executeProcessSignal(target, 'kill', {
    signalFn: async () => {
      throw {
        code: 'SERVICE_RUNNING',
        message: 'Process belongs to managed service "api" in project "web". Stop it from Services instead.',
        retryable: false,
      };
    },
    onRefresh,
  });
  expect(serviceRunning).toEqual({
    targetId: '4200:1000',
    tone: 'danger',
    message: 'Process belongs to managed service "api" in project "web". Stop it from Services instead.',
  });
  expect(refreshCount).toBe(5);

  const fallbackError = await executeProcessSignal(target, 'terminate', {
    signalFn: async () => {
      throw new Error('raw transport failure');
    },
    onRefresh,
  });
  expect(fallbackError).toEqual({
    targetId: '4200:1000',
    tone: 'danger',
    message: 'DevOS could not signal the selected process.',
  });
  expect(refreshCount).toBe(5);
});

test('continuous mode resets demand.armed and retries when selectProcesses or selectGpu fails', async () => {
  const time = timer();
  const client = new QueryClient();
  const procAttempts: boolean[] = [];
  const gpuAttempts: boolean[] = [];
  let failProc = true;
  let failGpu = true;

  const monitor = new SystemMonitor(
    client,
    async () => {
      throw new Error('Continuous mode should read from the native buffer.');
    },
    time,
    {
      configure: async () => {},
      read: async () => [
        {
          sequence: 1,
          snapshot: makeSnap(new Date(time.now()).toISOString(), cpu, memory),
        },
      ],
      selectProcesses: async (selected) => {
        procAttempts.push(selected);
        if (selected && failProc) {
          throw {
            code: 'TIMEOUT',
            message: 'Process demand update timed out.',
            retryable: true,
          };
        }
      },
      selectGpu: async (selected) => {
        gpuAttempts.push(selected);
        if (selected && failGpu) {
          throw {
            code: 'UNAVAILABLE',
            message: 'GPU monitor unavailable.',
            retryable: true,
          };
        }
      },
    },
  );
  const data = () => client.getQueryData<MonitorData>(systemMonitorKey)!;

  monitor.setPreferences('continuous', 1_000);
  monitor.setAttention('focused');
  monitor.setProcessesSelected(true);
  monitor.setGpuSelected(true);
  for (let tick = 0; tick < 6; tick++) await Promise.resolve();

  expect(procAttempts).toEqual([true]);
  expect(gpuAttempts).toEqual([true]);
  expect(data().processes.failure).toBe('Process demand update timed out.');
  expect(data().gpu.failure).toBe('GPU monitor unavailable.');

  // Because demand.armed was reset on failure, toggling attention or retrying re-invokes select*(true).
  failProc = false;
  failGpu = false;
  monitor.setAttention('hidden');
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  expect(procAttempts).toEqual([true]);
  expect(gpuAttempts).toEqual([true]);

  monitor.setAttention('focused');
  for (let tick = 0; tick < 6; tick++) await Promise.resolve();
  expect(procAttempts).toEqual([true, true]);
  expect(gpuAttempts).toEqual([true, true]);
  expect(data().processes.failure).toBeNull();
  expect(data().gpu.failure).toBeNull();

  monitor.setProcessesSelected(false);
  monitor.setGpuSelected(false);
  monitor.setAttention('hidden');
  for (let tick = 0; tick < 4; tick++) await Promise.resolve();
  client.clear();
});

test('Selected process summary uses role="status" only on exit and barShift flips near-bottom context menu', () => {
  const t0 = '2026-04-16T08:00:00.000Z';
  const t1 = '2026-04-16T08:00:02.000Z';
  const worker = makeProcess(712, 'bg-worker', { id: '712:100', cpuPercent: 1.5, memoryBytes: 12 * 1024 ** 2 });
  const sibling = makeProcess(713, 'idle-sibling', { id: '713:100', cpuPercent: 0.0, memoryBytes: 8 * 1024 ** 2 });
  const activeState = recordProcesses(emptyProcesses, makeProcessSnapshot(t0, [worker, sibling]));
  const exitedState = recordProcesses(activeState, makeProcessSnapshot(t1, [sibling]));
  const target = { id: worker.id, pid: worker.pid, name: worker.name };

  const activeMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t0), processes: activeState }}
      initialSelection={target}
    />,
  );
  const activeSummary = activeMarkup.match(/<p[^>]*class="processes-selected-summary"[^>]*>/)?.[0] ?? '';
  expect(activeSummary).toContain('class="processes-selected-summary"');
  expect(activeSummary).not.toContain('role="status"');

  const exitedMarkup = renderToStaticMarkup(
    <ProcessesPanel
      data={{ ...emptyMonitor, active: true, now: Date.parse(t1), processes: exitedState }}
      initialSelection={target}
    />,
  );
  const exitedSummary = exitedMarkup.match(/<p[^>]*class="processes-selected-summary"[^>]*>/)?.[0] ?? '';
  expect(exitedSummary).toContain('role="status"');

  // Near the bottom of a 500px panel, adding the 42px selected-bar shift pushes clientY into upward bucket yBucket === 9.
  const panelRect = { left: 0, top: 0, width: 800, height: 500 };
  expect(computeContextMenuBuckets(240, 420, panelRect)).toEqual({ xBucket: 2, yBucket: 8 });
  expect(computeContextMenuBuckets(240, 420 + 42, panelRect)).toEqual({ xBucket: 2, yBucket: 9 });
});

test('StorageDiskCard formats Windows drive mount points and escapes bidi control characters', () => {
  const sampledAt = '2026-12-06T00:00:00.000Z';
  const diskIo = resolveSubsystem(
    { ...emptyMonitor, active: true, now: Date.parse(sampledAt) },
    'diskIo',
  );
  const sharedWinStorage = resolveSubsystem(
    {
      ...emptyMonitor,
      active: true,
      now: Date.parse(sampledAt),
      storage: {
        sampledAt,
        reading: {
          status: 'ready',
          mounts: [
            {
              id: 'root',
              label: 'System & Home',
              mountPoint: 'C:\\',
              filesystem: 'ntfs',
              sharedHome: true,
              totalBytes: 500 * 1024 ** 3,
              usedBytes: 200 * 1024 ** 3,
              availableBytes: 300 * 1024 ** 3,
            },
          ],
          issue: null,
        },
      },
    },
    'storage',
  );
  const sharedMarkup = renderToStaticMarkup(
    <StorageDiskCard storage={sharedWinStorage} diskIo={diskIo} />,
  );
  expect(sharedMarkup).toContain('System &amp; Home');
  expect(sharedMarkup).toContain('C:\\ · Shared ntfs volume');
  expect(sharedMarkup).not.toContain('(/ &amp; /home)');

  const splitWinStorage = resolveSubsystem(
    {
      ...emptyMonitor,
      active: true,
      now: Date.parse(sampledAt),
      storage: {
        sampledAt,
        reading: {
          status: 'ready',
          mounts: [
            {
              id: 'root',
              label: 'System',
              mountPoint: 'C:\\',
              filesystem: 'ntfs',
              sharedHome: false,
              totalBytes: 500 * 1024 ** 3,
              usedBytes: 200 * 1024 ** 3,
              availableBytes: 300 * 1024 ** 3,
            },
            {
              id: 'home',
              label: 'Home',
              mountPoint: 'D:\\\u202e',
              filesystem: 'refs',
              sharedHome: false,
              totalBytes: 1000 * 1024 ** 3,
              usedBytes: 100 * 1024 ** 3,
              availableBytes: 900 * 1024 ** 3,
            },
          ],
          issue: null,
        },
      },
    },
    'storage',
  );
  const splitMarkup = renderToStaticMarkup(
    <StorageDiskCard storage={splitWinStorage} diskIo={diskIo} />,
  );
  expect(splitMarkup).toContain('C:\\ · ntfs');
  expect(splitMarkup).toContain('D:\\\\u{202e} · refs');
});
