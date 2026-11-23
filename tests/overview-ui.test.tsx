import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { QueryClient } from '@tanstack/react-query';
import { createMemoryHistory, createRootRoute, createRoute, createRouter, RouterContextProvider } from '@tanstack/react-router';
import type { ComponentProps } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { usesSystemMonitor } from '../src/app/navigation';
import { overviewListenerCounts } from '../src/features/overview/overview-data';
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

test('partial socket coverage preserves observed zero and keeps the total unknown', () => {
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
  expect(html).toContain('Total sockets </span>Unknown');
  expect(html).toContain('<dt>TCP IPv4</dt><dd>0</dd>');
  expect(html).toContain('<dt>TCP IPv6</dt><dd>2 observed</dd>');
  expect(html).toContain('<dt>UDP IPv4</dt><dd>0 observed</dd>');
  expect(html).toContain('<dt>UDP IPv6</dt><dd>Unknown</dd>');
  expect(render()).toContain('Registered projects </span>Unknown');
  expect(render()).toContain('Total sockets </span>Unknown');
});

test('workspace shows at most five recent projects with exact inspector links', () => {
  const projects: Project[] = Array.from({ length: 7 }, (_, index) => ({
    id: 'project-' + index, name: 'Fixture ' + index, canonicalPath: '/tmp/fixture-' + index, createdAt: stamp,
    rootState: 'available', manifests: [],
  }));
  const html = render({ workspace: { data: projects } });
  expect(html).toContain('7<span> projects</span>');
  expect(html).toContain('/workspace?project=project-6');
  expect(html).not.toContain('Fixture 1');
  expect(html.match(/\/workspace\?project=/g)).toHaveLength(5);
  expect(html.indexOf('Fixture 6')).toBeLessThan(html.indexOf('Fixture 2'));
});

test('overview requests the count-only IPC and schedules no listener refetch interval', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const client = new QueryClient();
  const calls: unknown[] = [];
  try {
    mockIPC((command, payload) => {
      calls.push([command, payload]);
      return counts;
    });
    expect(await client.fetchQuery(overviewListenerCounts)).toEqual(counts);
    expect(calls).toEqual([['get_listener_counts', {}]]);
    expect(overviewListenerCounts.refetchInterval).toBe(false);
  } finally {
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
