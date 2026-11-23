import { expect, test } from 'bun:test';
import { QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { observeWindowAttention } from '../src/app/window-attention';
import { SystemScreen } from '../src/features/system/system-page';
import {
  emptyMonitor, SystemMonitor, systemMonitorKey, type MonitorData,
} from '../src/features/system/system-monitor';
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
  resolve({ sampledAt: new Date(start).toISOString(), cpu: warming, memory });
  await first;
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.fetching).toBe(false);

  expect(time.pending()).toBe(1);
  time.advance(1_849);
  expect(calls).toBe(1);
  time.advance(1);
  expect(calls).toBe(2);
  const second = monitor.refresh();
  resolve({ sampledAt: new Date(start + 2_000).toISOString(), cpu, memory });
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
  resolve({ sampledAt: new Date(start).toISOString(), cpu: warming, memory });
  await beforePause;
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.snapshot).toBeNull();
  expect(time.pending()).toBe(0);

  Object.assign(page, { visibilityState: 'visible' });
  page.dispatchEvent(new Event('visibilitychange'));
  time.advance(0);
  const resumed = monitor.refresh();
  resolve({ sampledAt: new Date(time.now()).toISOString(), cpu: warming, memory });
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
  complete({ sampledAt: new Date(start).toISOString(), cpu, memory });
  await initial;

  time.advance(4_699);
  expect(starts).toEqual([0]);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.cpu?.reading.usagePercent).toBe(0);
  time.advance(1);
  const unfocused = monitor.refresh();
  complete({ sampledAt: new Date(time.now()).toISOString(), cpu, memory });
  await unfocused;
  time.advance(1_000);
  focused = true;
  windowEvents.dispatchEvent(new Event('focus'));
  time.advance(999);
  expect(starts).toEqual([0, 5_000]);
  time.advance(1);
  expect(starts).toEqual([0, 5_000, 7_000]);
  const focusedRead = monitor.refresh();
  complete({ sampledAt: new Date(time.now()).toISOString(), cpu, memory });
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
    return { sampledAt: new Date(start).toISOString(), cpu, memory };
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
  const monitor = new SystemMonitor(client, async () => ({
    sampledAt: new Date(time.now()).toISOString(),
    cpu,
    memory: time.elapsed() === 0 ? memory : denied,
  }), time);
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
  const current = { ...active, snapshot: { sampledAt, cpu, memory },
    cpu: { sampledAt, reading: cpu }, memory: { sampledAt, reading: memory } };
  const warmingSnapshot = { sampledAt, cpu: warming, memory: denied };
  const failure = { code: 'TIMEOUT', message: 'System sample timed out.', retryable: true } as const;
  const cases: { data: MonitorData; message: string; unknown?: number }[] = [
    { data: emptyMonitor, message: 'Paused', unknown: 2 },
    { data: active, message: 'Waiting for a fresh sample', unknown: 2 },
    { data: { ...active, fetching: true }, message: 'Waiting for a fresh sample', unknown: 2 },
    { data: { ...active, snapshot: { ...warmingSnapshot, memory }, memory: current.memory }, message: 'Sampling CPU', unknown: 1 },
    { data: { ...active, snapshot: warmingSnapshot }, message: 'Permission denied.', unknown: 2 },
    { data: { ...active, snapshot: { sampledAt, cpu, memory: denied }, cpu: current.cpu }, message: 'Permission denied.', unknown: 1 },
    { data: current, message: 'Current sample', unknown: 0 },
    { data: { ...current, fetching: true }, message: 'Current sample' },
    { data: { ...current, active: false }, message: 'Stale · Paused' },
    { data: { ...current, awaitingFresh: true }, message: 'Stale · Waiting for a fresh sample' },
    { data: { ...current, now: start + 12_001 }, message: 'Stale · Waiting for a fresh sample' },
    { data: { ...current, snapshot: { sampledAt, cpu, memory: denied } }, message: 'Stale · Permission denied.' },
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
