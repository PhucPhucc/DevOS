import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { QueryClient } from '@tanstack/react-query';
import { createMemoryHistory, createRootRoute, createRoute, createRouter, RouterContextProvider } from '@tanstack/react-router';
import type { ComponentProps } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { usesSystemMonitor } from '../src/app/navigation';
import { observeWindowAttention } from '../src/app/window-attention';
import { createOverviewCountsPoll, overviewListenerCounts } from '../src/features/overview/overview-data';
import { OverviewScreen } from '../src/features/overview/overview-page';
import { emptyMonitor, SystemMonitor, systemMonitorKey } from '../src/features/system/system-monitor';
import type { ListenerCounts } from '../src/ipc/listeners';
import type { SystemSnapshot } from '../src/ipc/system';
import type { Project } from '../src/ipc/workspace';

const stamp = '2026-11-23T12:00:00.000Z';
const root = createRootRoute();
const router = createRouter({
  history: createMemoryHistory({ initialEntries: ['/'] }),
  routeTree: root.addChildren([
    createRoute({ getParentRoute: () => root, path: '/' }),
    createRoute({ getParentRoute: () => root, path: '/workspace', validateSearch: (search) => search }),
    createRoute({ getParentRoute: () => root, path: '/services' }),
    createRoute({ getParentRoute: () => root, path: '/system' }),
    createRoute({ getParentRoute: () => root, path: '/settings' }),
  ]),
});

const counts: ListenerCounts = {
  sampledAt: stamp,
  tables: [
    { source: 'tcp4', status: 'complete', observedCount: 0 },
    { source: 'tcp6', status: 'complete', observedCount: 2 },
    { source: 'udp4', status: 'complete', observedCount: 0 },
    { source: 'udp6', status: 'complete', observedCount: 1 },
  ],
  issues: [],
};

const readyCpu = { status: 'ready', usagePercent: 0, intervalMs: 2_000, issue: null } as const;
const snapshot: SystemSnapshot = {
  sampledAt: stamp,
  cpu: readyCpu,
  memory: { status: 'unavailable', usedBytes: null, totalBytes: null, availableBytes: null,
    issue: { source: 'memory', code: 'PERMISSION_DENIED', affectedCount: 1 } },
  swap: { status: 'notConfigured', totalBytes: 0, availableBytes: 0, usedBytes: 0, issue: null },
  loadAverage: { status: 'ready', one: 0.1, five: 0.1, fifteen: 0.1, logicalCores: 4, issue: null },
  storage: { status: 'unavailable', mounts: [], issue: { source: 'storage', code: 'SOURCE_MISSING', affectedCount: 0 } },
  diskIo: { status: 'unavailable', readBytesPerSec: null, writeBytesPerSec: null, intervalMs: null, deviceCount: null, issue: { source: 'diskIo', code: 'SOURCE_MISSING', affectedCount: 0 } },
  network: { status: 'unavailable', rxBytesPerSec: null, txBytesPerSec: null, totalRxBytes: null, totalTxBytes: null, intervalMs: null, interfaceCount: null, interfaces: null, issue: { source: 'network', code: 'SOURCE_MISSING', affectedCount: 0 } },
  thermals: { status: 'unavailable', sensors: [], issue: { source: 'thermals', code: 'SOURCE_MISSING', affectedCount: 0 } },
};

function render(overrides: Partial<ComponentProps<typeof OverviewScreen>> = {}) {
  return renderToStaticMarkup(
    <RouterContextProvider router={router}>
      <OverviewScreen workspace={{}} listeners={{}} system={emptyMonitor}
        storage={{ status: 'loading', title: 'Checking storage', detail: 'Storage is opening.' }}
        onRegister={() => {}} onRefresh={() => {}} {...overrides} />
    </RouterContextProvider>,
  );
}

test('an independent Workspace and storage failure leaves socket counts and CPU usable', () => {
  const html = render({
    workspace: { error: 'Workspace storage is inaccessible.' },
    storage: { status: 'denied', title: 'Permission denied', detail: 'Settings storage cannot be opened.' },
    listeners: { data: counts },
    system: {
      ...emptyMonitor, active: true, snapshot,
      cpu: { sampledAt: stamp, reading: readyCpu },
    },
  });
  expect(html).toContain('Workspace storage is inaccessible.');
  expect(html).toContain('Settings storage cannot be opened.');
  expect(html).toContain('3<span> sockets</span>');
  expect(html).toContain('<dt>TCP IPv4</dt><dd>0</dd>');
  expect(html).toContain('>0.0%</dd>');
  expect(html).toContain('<dt>RAM</dt><dd class="overview-value">Unknown</dd>');
  expect(html).toContain('network namespace');
  expect(html).toContain('dateTime="' + stamp + '"');
});

test('partial socket coverage preserves observed zero and shows the aggregate lower bound', () => {
  const html = render({
    workspace: { data: [] },
    listeners: { error: 'Count refresh timed out.', data: { ...counts, tables: [
      { source: 'tcp4', status: 'complete', observedCount: 0 },
      { source: 'tcp6', status: 'partial', observedCount: 2 },
      { source: 'udp4', status: 'partial', observedCount: 0 },
      { source: 'udp6', status: 'unavailable', observedCount: null },
    ] } },
  });
  expect(html).toContain('No registered projects');
  expect(html).toContain('Partial listener inventory');
  expect(html).toContain('Stale · Count refresh timed out.');
  expect(html).toContain('Total sockets </span>At least 2');
  expect(html).toContain('<dt>TCP IPv4</dt><dd>0</dd>');
  expect(html).toContain('<dt>TCP IPv6</dt><dd>2 observed</dd>');
  expect(html).toContain('<dt>UDP IPv4</dt><dd>0 observed</dd>');
  expect(html).toContain('<dt>UDP IPv6</dt><dd>Unknown</dd>');
  expect(render()).toContain('Registered projects </span>Unknown');
  expect(render()).toContain('Total sockets </span>Unknown');
  const empty = { ...counts, tables: counts.tables.map((table) => ({ ...table, observedCount: 0 })) };
  expect(render({ listeners: { data: empty } })).toContain('Total sockets </span>0<span> sockets</span>');
  const partialZero: ListenerCounts = { ...empty, tables: [
    { source: 'tcp4', status: 'partial', observedCount: 0 },
    { source: 'tcp6', status: 'unavailable', observedCount: null },
  ] };
  expect(render({ listeners: { data: partialZero } })).toContain('Total sockets </span>At least 0');
});

test('workspace shows at most five recent projects with exact inspector links', () => {
  const projects: Project[] = Array.from({ length: 7 }, (_, index) => ({
    id: 'project-' + index, name: 'Fixture ' + index, canonicalPath: '/tmp/fixture-' + index, createdAt: stamp,
    rootState: 'available', canReverify: false, manifests: [],
  }));
  const html = render({ workspace: { data: projects } });
  expect(html).toContain('7<span> projects</span>');
  expect(html).toContain('/workspace?project=project-6');
  expect(html).not.toContain('Fixture 1');
  expect(html.match(/\/workspace\?project=/g)).toHaveLength(5);
  expect(html.indexOf('Fixture 6')).toBeLessThan(html.indexOf('Fixture 2'));

  for (const count of [1, 2]) {
    const html = render({
      workspace: { data: projects.slice(0, count), error: 'Workspace refresh failed.' },
      registration: { pending: true },
    });
    expect(html).toMatch(/projects?<\/span><\/p><ul class="overview-projects"/);
    expect(html.indexOf('Workspace refresh failed.')).toBeGreaterThan(html.indexOf('Fixture 0'));
    expect(html.indexOf('Registering project…')).toBeGreaterThan(html.indexOf('Fixture 0'));
  }
});

test('Overview polls only count IPC at 2s and 5s, retains stale data, and stops hidden or off-route', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const client = new QueryClient();
  const calls: unknown[] = [];
  let elapsed = 0;
  const queue = new Map<() => void, number>();
  const clock = {
    elapsed: () => elapsed,
    schedule(run: () => void, delay: number) {
      queue.set(run, elapsed + delay);
      return () => { queue.delete(run); };
    },
  };
  const poll = createOverviewCountsPoll(client, clock);
  const webview = new EventTarget() as Window;
  const page = Object.assign(new EventTarget(), { visibilityState: 'hidden', hasFocus: () => true }) as Document;
  const close = observeWindowAttention(poll.setAttention, page, webview);
  async function advance(to: number) {
    elapsed = to;
    for (const [run, due] of [...queue]) {
      if (due > elapsed) continue;
      queue.delete(run);
      run();
      await poll.refresh();
    }
  }
  try {
    mockIPC((command, payload) => {
      calls.push([elapsed, command, payload]);
      if (elapsed === 4_000) throw new Error('Count refresh failed.');
      if (elapsed === 9_000) {
        return { ...counts, tables: counts.tables.map((table) => ({ ...table, status: 'unavailable', observedCount: null })) };
      }
      return { ...counts, sampledAt: new Date(elapsed).toISOString() };
    });
    await poll.refresh();
    expect(calls).toEqual([]);
    Object.assign(page, { visibilityState: 'visible' });
    page.dispatchEvent(new Event('visibilitychange'));
    await advance(0);
    await advance(1_999);
    expect(calls).toHaveLength(1);
    await advance(2_000);
    const previous = client.getQueryData(overviewListenerCounts.queryKey);
    await advance(4_000);
    expect(client.getQueryState(overviewListenerCounts.queryKey)).toMatchObject({ status: 'error', data: previous });
    webview.dispatchEvent(new Event('blur'));
    await advance(8_999);
    expect(calls).toHaveLength(3);
    await advance(9_000);
    const denied = client.getQueryState(overviewListenerCounts.queryKey);
    expect(denied?.error?.message).toBe('Listener data unavailable.');
    expect(denied).toMatchObject({ data: previous });
    expect(render({ listeners: { data: denied?.data, error: denied?.error?.message } })).toContain('Stale · Listener data unavailable.');

    webview.dispatchEvent(new Event('pagehide'));
    await advance(20_000);
    await poll.refresh();
    expect(calls).toHaveLength(4);
    webview.dispatchEvent(new Event('pageshow'));
    await advance(20_000);
    expect(client.getQueryState(overviewListenerCounts.queryKey)?.status).toBe('success');
    close(); // Overview unmounted when navigating to System or Services.
    await advance(30_000);
    expect(queue.size).toBe(0);
    expect(calls).toEqual([0, 2_000, 4_000, 9_000, 20_000].map((at) => [at, 'get_listener_counts', {}]));
    expect(overviewListenerCounts.refetchInterval).toBe(false);
  } finally {
    close();
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});

test('Overview and System share a single cadence and cached history across route switches', async () => {
  let elapsed = 0;
  const queue = new Map<() => void, number>();
  const client = new QueryClient();
  const reads: number[] = [];
  const monitor = new SystemMonitor(client, async () => {
    reads.push(elapsed);
    return { ...snapshot, sampledAt: new Date(elapsed).toISOString() };
  }, {
    now: () => elapsed, elapsed: () => elapsed,
    schedule(run, delay) {
      queue.set(run, elapsed + delay);
      return () => { queue.delete(run); };
    },
  });
  let requested = false;
  function navigate(path: string) {
    const next = usesSystemMonitor(path);
    if (next !== requested) monitor.setAttention(next ? 'focused' : 'hidden');
    requested = next;
  }
  async function advance(to: number) {
    elapsed = to;
    for (const [run, due] of [...queue]) {
      if (due > elapsed) continue;
      queue.delete(run);
      run();
    }
    await Promise.resolve();
    await Promise.resolve();
  }
  navigate('/');
  await advance(0);
  navigate('/system');
  navigate('/');
  expect(queue.size).toBe(1);
  await advance(1_999);
  expect(reads).toEqual([0]);
  await advance(2_000);
  expect(reads).toEqual([0, 2_000]);
  expect(client.getQueryData(systemMonitorKey)).toMatchObject({ history: [{ cpuPercent: 0 }, { cpuPercent: 0 }] });
  navigate('/services');
  expect(queue.size).toBe(0);
  await advance(10_000);
  expect(reads).toEqual([0, 2_000]);
  client.clear();
});

test('Overview SystemSummary displays clear statuses and never renders Stale · null', () => {
  const freshHtml = render({
    system: {
      ...emptyMonitor,
      active: true,
      now: Date.parse(stamp),
      snapshot,
      cpu: { sampledAt: stamp, reading: readyCpu },
      memory: {
        sampledAt: stamp,
        reading: {
          status: 'ready',
          usedBytes: 4 * 1024 ** 3,
          totalBytes: 16 * 1024 ** 3,
          availableBytes: 12 * 1024 ** 3,
          issue: null,
        },
      },
    },
  });
  expect(freshHtml).toContain('title="Current sample"');
  expect(freshHtml).toContain('title="Stale · Permission denied."');
  expect(freshHtml).not.toContain('Stale · null');

  const pausedStaleHtml = render({
    system: {
      ...emptyMonitor,
      active: false,
      now: Date.parse(stamp),
      cpu: { sampledAt: stamp, reading: readyCpu },
    },
  });
  expect(pausedStaleHtml).toContain('title="Stale · Paused"');
  expect(pausedStaleHtml).not.toContain('Stale · null');

  // Even when a cached reading ages out while awaitingFresh is false and snapshot is ready,
  // Overview falls back to "Waiting for a fresh sample" instead of "Stale · null".
  const agedStamp = '2026-11-23T11:59:00.000Z';
  const agedStaleHtml = render({
    system: {
      ...emptyMonitor,
      active: true,
      awaitingFresh: false,
      now: Date.parse(stamp),
      snapshot,
      cpu: { sampledAt: agedStamp, reading: readyCpu },
    },
  });
  expect(agedStaleHtml).toContain('title="Stale · Waiting for a fresh sample"');
  expect(agedStaleHtml).not.toContain('Stale · null');
});
