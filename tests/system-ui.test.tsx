import { expect, test } from 'bun:test';
import { QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { bindWindowAttention } from '../src/app/window-attention';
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

  monitor.setActive(true);
  time.advance(0);
  const first = monitor.refresh();
  expect(monitor.refresh()).toBe(first);
  expect(calls).toBe(1);
  time.advance(150);
  resolve({ sampledAt: new Date(start).toISOString(), cpu: warming, memory });
  await first;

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
  monitor.setActive(false);
});

test('startup hidden, blur and route exit perform no new reads and discard an in-flight result', async () => {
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
  const unbind = bindWindowAttention(monitor, page, windowEvents);
  time.advance(5_000);
  expect(calls).toBe(0);

  Object.assign(page, { visibilityState: 'visible' });
  page.dispatchEvent(new Event('visibilitychange'));
  time.advance(0);
  const beforePause = monitor.refresh();
  expect(calls).toBe(1);

  // Niri kept the page "visible" after focus moved to another workspace.
  windowEvents.dispatchEvent(new Event('blur'));
  time.advance(8_000);
  await monitor.refresh();
  expect(calls).toBe(1);
  resolve({ sampledAt: new Date(start).toISOString(), cpu: warming, memory });
  await beforePause;
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.snapshot).toBeNull();
  expect(time.pending()).toBe(0);

  windowEvents.dispatchEvent(new Event('focus'));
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

test('a manual refresh served by the native cache leaves the automatic sample on schedule', async () => {
  const time = timer();
  const client = new QueryClient();
  const calls: number[] = [];
  const monitor = new SystemMonitor(client, async () => {
    calls.push(time.elapsed());
    return { sampledAt: new Date(start).toISOString(), cpu, memory };
  }, time);

  monitor.setActive(true);
  await monitor.refresh();
  time.advance(500);
  await monitor.refresh();
  time.advance(1_500);
  await monitor.refresh();

  expect(calls).toEqual([0, 500, 2_000]);
  expect(client.getQueryData<MonitorData>(systemMonitorKey)?.history).toHaveLength(1);
  monitor.setActive(false);
});

test('failed reads leave independent last verified values and history is bounded', async () => {
  const time = timer();
  const client = new QueryClient();
  const monitor = new SystemMonitor(client, async () => ({
    sampledAt: new Date(time.now()).toISOString(),
    cpu,
    memory: time.elapsed() === 0 ? memory : denied,
  }), time);
  monitor.setActive(true);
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
  monitor.setActive(false);
});

test('the same chart, value and status slots exist for loading, sampling and unavailable states', () => {
  const snapshot = { sampledAt: new Date(start).toISOString(), cpu: warming, memory: denied };
  for (const data of [{ ...emptyMonitor, active: true, fetching: true }, {
    ...emptyMonitor, active: true, snapshot,
  }]) {
    const markup = renderToStaticMarkup(<SystemScreen data={data} refresh={async () => {}} />);
    expect(markup.match(/class="metric-chart"/g)).toHaveLength(2);
    expect(markup.match(/class="metric-value"/g)).toHaveLength(2);
    expect(markup.match(/class="metric-time muted"/g)).toHaveLength(2);
    expect(markup.match(/>Unknown</g)).toHaveLength(2);
    expect(markup).toContain(data.snapshot ? 'Sampling CPU' : 'Waiting for a fresh sample');
    if (data.snapshot) expect(markup).toContain('Permission denied.');
  }
});
