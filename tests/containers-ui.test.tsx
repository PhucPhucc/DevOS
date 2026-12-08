import { expect, test } from 'bun:test';
import { QueryClient } from '@tanstack/react-query';
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterContextProvider,
} from '@tanstack/react-router';
import type { ComponentProps } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import type { PollClock } from '../src/app/attention-poll';
import { formatNavShortcutTitle, routes } from '../src/app/navigation';
import {
  ContainerLogsMonitor,
  containerLogsKey,
} from '../src/features/containers/container-logs';
import {
  ContainerMonitor,
  containerInventoryKey,
  emptyContainerFeed,
  type ContainerFeed,
} from '../src/features/containers/container-monitor';
import {
  ContainersScreen,
  formatContainerActionFeedback,
} from '../src/features/containers/containers-page';
import type { ContainerDetail, ContainerInventorySnapshot, ContainerLogs } from '../src/ipc/containers';
import type { Project } from '../src/ipc/workspace';

const stamp = '2026-11-26T00:00:00.000Z';

const root = createRootRoute();
const router = createRouter({
  history: createMemoryHistory({ initialEntries: ['/containers'] }),
  routeTree: root.addChildren([
    createRoute({ getParentRoute: () => root, path: '/' }),
    createRoute({
      getParentRoute: () => root,
      path: '/workspace',
      validateSearch: (search) => search,
    }),
    createRoute({ getParentRoute: () => root, path: '/services' }),
    createRoute({ getParentRoute: () => root, path: '/system' }),
    createRoute({ getParentRoute: () => root, path: '/containers' }),
    createRoute({ getParentRoute: () => root, path: '/linux' }),
    createRoute({ getParentRoute: () => root, path: '/settings' }),
  ]),
});

const sampleProject: Project = {
  id: 'proj-1',
  canonicalPath: '/home/dev/web-stack',
  name: 'web-stack',
  createdAt: stamp,
  rootState: 'available',
  canReverify: false,
  manifests: ['package.json'],
};

const sampleSnapshot: ContainerInventorySnapshot = {
  sampledAt: stamp,
  adapterStatus: 'available',
  socketScope: 'system',
  engineVersion: '28.1.0',
  apiVersion: '1.47',
  containers: [
    {
      id: 'abcdef0123456789abcdef0123456789',
      shortId: 'abcdef012345',
      name: 'api-server',
      image: 'node:22-alpine',
      commandPreview: 'node server.js',
      state: 'running',
      statusText: 'Up 2 hours (healthy)',
      health: 'healthy',
      createdAt: stamp,
      ports: [
        {
          containerPort: 3000,
          protocol: 'tcp',
          hostIp: '127.0.0.1',
          hostPort: 3000,
          scope: 'loopback',
        },
      ],
      compose: {
        project: 'web-stack',
        service: 'api',
        containerNumber: 1,
        oneOff: false,
        projectId: 'proj-1',
      },
    },
    {
      id: '11112222333344445555666677778888',
      shortId: '111122223333',
      name: 'redis-standalone',
      image: 'redis:7-alpine',
      commandPreview: 'redis-server',
      state: 'exited',
      statusText: 'Exited (0) 3 minutes ago',
      health: 'none',
      createdAt: stamp,
      ports: [],
      compose: null,
    },
  ],
  images: [
    {
      id: 'sha256:999988887777',
      shortId: '999988887777',
      repository: 'node',
      tag: '22-alpine',
      sizeBytes: 120 * 1024 * 1024,
      containersCount: 1,
      createdAt: stamp,
    },
  ],
  networks: [
    {
      id: 'net123456789',
      shortId: 'net123456789',
      name: 'web-stack_default',
      driver: 'bridge',
      scope: 'local',
      internal: false,
      attachable: true,
      composeProject: 'web-stack',
    },
  ],
  volumes: [
    {
      name: 'web-stack_pgdata',
      driver: 'local',
      scope: 'local',
      createdAt: stamp,
      composeProject: 'web-stack',
    },
  ],
  issues: [],
};

const sampleDetail: ContainerDetail = {
  sampledAt: stamp,
  id: 'abcdef0123456789abcdef0123456789',
  shortId: 'abcdef012345',
  name: 'api-server',
  image: 'node:22-alpine',
  imageId: '999988887777',
  state: 'running',
  statusText: 'running',
  health: 'healthy',
  exitCode: 0,
  errorMessage: null,
  createdAt: stamp,
  startedAt: stamp,
  finishedAt: null,
  command: ['node', 'server.js', '--token', '[REDACTED]'],
  workingDir: '/app',
  restartPolicy: 'unless-stopped',
  restartMaxRetries: 3,
  networkMode: 'web-stack_default',
  ports: sampleSnapshot.containers[0].ports,
  networks: [{ networkName: 'web-stack_default', ipv4Address: '172.18.0.2', ipv6Address: null }],
  mounts: [{ kind: 'bind', volumeName: null, destination: '/app', readOnly: true }],
  envPreview: { visibleNames: ['NODE_ENV', 'PORT'], redactedCount: 2 },
  compose: sampleSnapshot.containers[0].compose,
};

function render(overrides: Partial<ComponentProps<typeof ContainersScreen>> = {}) {
  return renderToStaticMarkup(
    <RouterContextProvider router={router}>
      <ContainersScreen
        dockerEnabled={true}
        inventory={{
          ...emptyContainerFeed,
          active: true,
          latest: sampleSnapshot,
          lastUsable: sampleSnapshot,
        }}
        projects={[sampleProject]}
        selectedContainerId={sampleSnapshot.containers[0].id}
        detail={{ data: sampleDetail }}
        {...overrides}
      />
    </RouterContextProvider>,
  );
}

test('navigation preserves Containers and includes Linux before Settings', () => {
  expect(routes.map((r) => r.to)).toEqual([
    '/',
    '/workspace',
    '/services',
    '/system',
    '/containers',
    '/linux',
    '/profiles',
    '/settings',
  ]);
  expect(routes.map((r, i) => formatNavShortcutTitle(r.label, i))).toEqual([
    'Overview (Ctrl+1)',
    'Workspace (Ctrl+2)',
    'Services (Ctrl+3)',
    'System (Ctrl+4)',
    'Containers (Ctrl+5)',
    'Linux (Ctrl+6)',
    'Profiles (Ctrl+7)',
    'Settings (Ctrl+8)',
  ]);
  expect(routes.map((r) => r.section)).toEqual([
    'Workbench',
    'Workbench',
    'Workbench',
    'Host & Runtime',
    'Host & Runtime',
    'Host & Runtime',
    'Automation',
    undefined,
  ]);
});

test('disabled integration shows opt-in state without listing containers', () => {
  const html = render({
    dockerEnabled: false,
    inventory: emptyContainerFeed,
    selectedContainerId: null,
  });
  expect(html).toContain('Docker integration is disabled');
  expect(html).toContain('Enable Docker integration');
  expect(html).toContain('/run/docker.sock');
  expect(html).toContain('\\\\.\\pipe\\docker_engine');
  expect(html).not.toContain('api-server');
});

test('renders Compose groups, linked workspace project, standalone group, and secret-free inspector', () => {
  const closedInspectorHtml = render({ selectedContainerId: null });
  expect(closedInspectorHtml).not.toContain('class="inspector-pane"');
  expect(closedInspectorHtml).not.toContain('class="services-sampling"');
  expect(closedInspectorHtml).not.toContain('<th scope="col" data-column="status">');

  const html = render();
  expect(html.indexOf('class="view-tabs"')).toBeGreaterThan(-1);
  expect(html.indexOf('class="view-tabs"')).toBeLessThan(html.indexOf('class="filter-bar"'));
  expect(html.indexOf('Docker 28.1.0 · System socket')).toBeLessThan(html.indexOf('class="filter-bar"'));
  expect(html).not.toContain('class="services-sampling"');
  expect(html).not.toContain('<th scope="col" data-column="status">');
  expect(html).toContain('<dt>Status</dt><dd>Up 2 hours (healthy)</dd>');
  expect(html).toContain('Compose · web-stack (1)');
  expect(html).toContain('Standalone containers (1)');
  expect(html).toContain('Open web-stack in Workspace');
  expect(html).toContain('/workspace?project=proj-1');
  expect(html).toContain('127.0.0.1:3000→3000/tcp');
  expect(html).toContain('<details class="service-env-section inspector-disclosure" aria-label="Environment names">');
  expect(html).not.toContain('<details class="service-env-section inspector-disclosure" aria-label="Environment names" open=""');
  expect(html).toContain('Values are never exposed (2 sensitive variables filtered)');
  expect(html).toContain('NODE_ENV, PORT');
  expect(html).toContain('[REDACTED]');
  expect(html).toContain('>Stop</button>');
  expect(html).toContain('>Start</button>');
  expect(html).toContain('>Restart</span>');
});

test('renders pending action labels, feedback notices, and outcome copy cleanly', () => {
  const pendingHtml = render({
    pendingAction: { containerId: sampleSnapshot.containers[0].id, action: 'stop' },
  });
  expect(pendingHtml).toContain('Stopping…');

  const noticeHtml = render({
    actionNotice: {
      containerId: sampleSnapshot.containers[0].id,
      tone: 'error',
      message: 'The container was replaced before confirmation completed.',
    },
  });
  expect(noticeHtml).toContain('role="alert"');
  expect(noticeHtml).toContain('The container was replaced before confirmation completed.');

  expect(formatContainerActionFeedback('start', { outcome: 'completed', detail: sampleDetail })).toBe(
    'Container started.',
  );
  expect(formatContainerActionFeedback('stop', { outcome: 'cancelled' })).toBe(
    'Container action cancelled.',
  );
  expect(
    formatContainerActionFeedback('restart', { outcome: 'alreadyInState', detail: sampleDetail }),
  ).toBe('Container is already running.');
});

test('renders distinct socketMissing, permissionDenied, daemonUnavailable, unsupportedApi, and stale states', () => {
  const missing = render({
    inventory: {
      ...emptyContainerFeed,
      latest: { ...sampleSnapshot, adapterStatus: 'socketMissing', containers: [] },
      lastUsable: null,
    },
    selectedContainerId: null,
  });
  expect(missing).toContain('Docker socket not found');
  expect(missing).toContain('/run/docker.sock');

  const missingWindows = render({
    inventory: {
      ...emptyContainerFeed,
      latest: {
        ...sampleSnapshot,
        adapterStatus: 'socketMissing',
        socketScope: null,
        containers: [],
        issues: [
          {
            source: 'engine',
            code: 'READ_FAILED',
            message:
              'DevOS checked \\\\.\\pipe\\docker_engine and \\\\.\\pipe\\docker_engine_linux. Start Docker Desktop or Docker Engine on Windows to inspect containers.',
          },
        ],
      },
      lastUsable: null,
    },
    selectedContainerId: null,
  });
  expect(missingWindows).toContain('Docker socket not found');
  expect(missingWindows).toContain('\\\\.\\pipe\\docker_engine');
  expect(missingWindows).not.toContain('/run/docker.sock');

  const namedPipeHtml = render({
    inventory: {
      ...emptyContainerFeed,
      active: true,
      latest: { ...sampleSnapshot, socketScope: 'namedPipe' },
      lastUsable: { ...sampleSnapshot, socketScope: 'namedPipe' },
    },
  });
  expect(namedPipeHtml).toContain('Docker 28.1.0 · Named pipe');

  const rootlessHtml = render({
    inventory: {
      ...emptyContainerFeed,
      active: true,
      latest: { ...sampleSnapshot, socketScope: 'rootless' },
      lastUsable: { ...sampleSnapshot, socketScope: 'rootless' },
    },
  });
  expect(rootlessHtml).toContain('Docker 28.1.0 · Rootless socket');

  const denied = render({
    inventory: {
      ...emptyContainerFeed,
      latest: { ...sampleSnapshot, adapterStatus: 'permissionDenied', containers: [] },
      lastUsable: null,
    },
    selectedContainerId: null,
  });
  expect(denied).toContain('Docker socket permission denied');
  expect(denied).not.toContain('chmod');

  const unsupported = render({
    inventory: {
      ...emptyContainerFeed,
      latest: {
        ...sampleSnapshot,
        adapterStatus: 'unsupportedApi',
        containers: [],
        issues: [
          {
            source: 'engine',
            code: 'READ_FAILED',
            message: 'Podman socket detected. Podman support is planned for Phase 7.',
          },
        ],
      },
      lastUsable: null,
    },
    selectedContainerId: null,
  });
  expect(unsupported).toContain('Podman socket detected');

  const stale = render({
    inventory: {
      ...emptyContainerFeed,
      active: true,
      lastUsable: sampleSnapshot,
      failure: {
        code: 'DOCKER_UNAVAILABLE',
        message: 'Docker Engine daemon is not responding.',
        retryable: true,
      },
    },
  });
  expect(stale).toContain('Stale · Docker Engine daemon is not responding.');
  expect(stale).toContain('api-server');
});

test('renders Images, Networks, and Volumes read-only inventory tabs and filters rows', () => {
  expect(render({ initialTab: 'images' })).toContain('22-alpine');
  expect(render({ initialTab: 'networks' })).toContain('web-stack_default');
  expect(render({ initialTab: 'volumes' })).toContain('web-stack_pgdata');

  const filtered = render({ initialSearch: 'redis' });
  expect(filtered).toContain('redis-standalone');
  expect(filtered).not.toContain('Compose · web-stack');
});

test('ContainerMonitor schedules 2s focused, 5s unfocused, stops on hidden/reset, and retains stale snapshot', async () => {
  const client = new QueryClient();
  let elapsed = 0;
  const queue = new Map<() => void, number>();
  const clock: PollClock = {
    elapsed: () => elapsed,
    schedule(run, delay) {
      queue.set(run, elapsed + delay);
      return () => {
        queue.delete(run);
      };
    },
  };

  let call = 0;
  const monitor = new ContainerMonitor(
    client,
    async () => {
      call += 1;
      if (call === 2) {
        throw { code: 'TIMEOUT', message: 'Docker socket timed out.', retryable: true };
      }
      return {
        ...sampleSnapshot,
        sampledAt: `2026-11-26T00:00:0${call}.000Z`,
      };
    },
    clock,
  );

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

  monitor.setAttention('focused');
  await advance(0);
  expect(client.getQueryData<ContainerFeed>(containerInventoryKey)?.lastUsable?.sampledAt).toBe(
    '2026-11-26T00:00:01.000Z',
  );
  expect([...queue.values()]).toEqual([2_000]);

  monitor.setAttention('unfocused');
  expect([...queue.values()]).toEqual([5_000]);
  await advance(4_999);
  expect(call).toBe(1);
  await advance(5_000);
  const afterFailure = client.getQueryData<ContainerFeed>(containerInventoryKey);
  expect(afterFailure?.failure?.code).toBe('TIMEOUT');
  expect(afterFailure?.lastUsable?.sampledAt).toBe('2026-11-26T00:00:01.000Z');

  monitor.reset();
  expect(queue.size).toBe(0);
  expect(client.getQueryData<ContainerFeed>(containerInventoryKey)).toEqual(emptyContainerFeed);
  client.clear();
});

test('ContainerInspector Details | Logs tabs render demuxed entries, ANSI/bidi escaping, wrap/redaction notices, and controls', () => {
  const snapshot: ContainerLogs = {
    containerId: sampleDetail.id,
    sessionId: 'clog-1',
    active: true,
    status: 'available',
    unavailableReason: null,
    streamError: null,
    entries: [
      {
        sequence: 2,
        timestamp: '2026-11-26T00:00:01Z',
        stream: 'stdout',
        text: 'GET /health\x1b[32m 200\u202e',
        truncated: false,
        redacted: true,
      },
      {
        sequence: 3,
        timestamp: '2026-11-26T00:00:02Z',
        stream: 'stderr',
        text: 'slow upstream response',
        truncated: true,
        redacted: false,
      },
    ],
    firstRetainedSequence: 1,
    lastSequence: 3,
    hasMoreBefore: true,
    gapBeforeCursor: false,
    retainedBytes: 512,
    maxBytes: 1_048_576,
    droppedLines: 4,
    droppedBytes: 1024,
    truncatedLines: 1,
    redactedCount: 1,
  };

  const logsHtml = render({
    initialInspectorTab: 'logs',
    logs: { snapshot },
  });
  expect(logsHtml).toContain('role="tablist"');
  expect(logsHtml).toContain('Details');
  expect(logsHtml).toContain('Logs');
  expect(logsHtml).toContain('Following');
  expect(logsHtml).toContain('Clear view');
  expect(logsHtml).toContain('Copy');
  expect(logsHtml).toContain('OUT');
  expect(logsHtml).toContain('ERR');
  expect(logsHtml).toContain('GET /health\\u{1b}[32m 200\\u{202e}');
  expect(logsHtml).toContain('slow upstream response');
  expect(logsHtml).toContain('[line truncated]');
  expect(logsHtml).toContain('Load earlier');
  expect(logsHtml).toContain('1 redacted');
  expect(logsHtml).toContain('In-memory only (1 MiB/container)');

  const emptyExitedHtml = render({
    initialInspectorTab: 'logs',
    logs: {
      snapshot: {
        ...snapshot,
        active: false,
        entries: [],
        droppedLines: 0,
        droppedBytes: 0,
        truncatedLines: 0,
        redactedCount: 0,
        hasMoreBefore: false,
      },
    },
  });
  expect(emptyExitedHtml).toContain('This container has no retained stdout or stderr output.');

  const unavailableHtml = render({
    initialInspectorTab: 'logs',
    logs: {
      snapshot: {
        ...snapshot,
        active: false,
        status: 'unavailable',
        unavailableReason: 'malformedStream',
        streamError: 'Docker returned a malformed container log stream.',
        entries: [],
      },
    },
  });
  expect(unavailableHtml).toContain('Docker returned a malformed container log stream.');
});

test('ContainerLogsMonitor polls active containers, stops when exited, resets on session change, enforces 5-container LRU, and purges on reset', async () => {
  const client = new QueryClient();
  let elapsed = 0;
  const queue = new Map<() => void, number>();
  const clock: PollClock = {
    elapsed: () => elapsed,
    schedule(run, delay) {
      queue.set(run, elapsed + delay);
      return () => {
        queue.delete(run);
      };
    },
  };

  let call = 0;
  const monitor = new ContainerLogsMonitor(
    client,
    async (input) => {
      call += 1;
      const active = input.containerId === sampleDetail.id;
      return {
        containerId: input.containerId,
        sessionId: call >= 3 ? 'clog-reopened' : `clog-${input.containerId.slice(0, 4)}`,
        active,
        status: 'available',
        unavailableReason: null,
        streamError: null,
        entries: [
          {
            sequence: call >= 3 ? 1 : call,
            timestamp: '2026-11-26T00:00:00Z',
            stream: 'stdout',
            text: `line-${call}`,
            truncated: false,
            redacted: false,
          },
        ],
        firstRetainedSequence: 1,
        lastSequence: call >= 3 ? 1 : call,
        hasMoreBefore: false,
        gapBeforeCursor: false,
        retainedBytes: 32,
        maxBytes: 1_048_576,
        droppedLines: 0,
        droppedBytes: 0,
        truncatedLines: 0,
        redactedCount: 0,
      };
    },
    clock,
  );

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

  monitor.setAttention('focused');
  monitor.setTarget({ containerId: sampleDetail.id, enabled: true });
  await advance(0);
  expect(client.getQueryData<ContainerLogs>(containerLogsKey(sampleDetail.id))?.entries.map((e) => e.text)).toEqual([
    'line-1',
  ]);
  expect([...queue.values()]).toEqual([1_000]);

  await advance(1_000);
  expect(client.getQueryData<ContainerLogs>(containerLogsKey(sampleDetail.id))?.entries.map((e) => e.text)).toEqual([
    'line-1',
    'line-2',
  ]);

  // Session change replaces prior entries cleanly
  await advance(2_000);
  expect(client.getQueryData<ContainerLogs>(containerLogsKey(sampleDetail.id))?.sessionId).toBe(
    'clog-reopened',
  );
  expect(client.getQueryData<ContainerLogs>(containerLogsKey(sampleDetail.id))?.entries.map((e) => e.text)).toEqual([
    'line-3',
  ]);

  // Exited container stops calling readLogs after first fetch
  const callsBeforeExited = call;
  for (let i = 1; i <= 5; i += 1) {
    const cid = `${i.toString().repeat(12)}`;
    monitor.setTarget({ containerId: cid, enabled: true });
    await advance(2_000 + i * 1_000);
  }
  expect(call).toBe(callsBeforeExited + 5);
  // First active container was evicted from the 5-container client LRU cache
  expect(client.getQueryData(containerLogsKey(sampleDetail.id))).toBeUndefined();
  // Re-advancing 1s on already-fetched exited container does not trigger extra IPC calls
  await advance(8_000);
  expect(call).toBe(callsBeforeExited + 5);

  // reset() purges all client log queries and cancels timers
  monitor.reset();
  expect(queue.size).toBe(0);
  expect(client.getQueryData(containerLogsKey('555555555555'))).toBeUndefined();
  client.clear();
});

test('ContainerLogsMonitor parks timers on exited containers, resyncs tail after paused overflow, and clamps loadEarlier to 2000 entries', async () => {
  const client = new QueryClient();
  let elapsed = 0;
  const queue = new Map<() => void, number>();
  const clock: PollClock = {
    elapsed: () => elapsed,
    schedule(run, delay) {
      queue.set(run, elapsed + delay);
      return () => {
        queue.delete(run);
      };
    },
  };

  const calls: Array<{
    containerId: string;
    afterSequence?: number;
    beforeSequence?: number;
    limit?: number;
  }> = [];

  const makeEntries = (fromSeq: number, toSeq: number) =>
    Array.from({ length: Math.max(0, toSeq - fromSeq + 1) }, (_, idx) => {
      const seq = fromSeq + idx;
      return {
        sequence: seq,
        timestamp: '2026-11-26T00:00:00Z',
        stream: 'stdout' as const,
        text: `row-${seq}`,
        truncated: false,
        redacted: false,
      };
    });

  let mode: 'exited' | 'pausedOverflow' | 'clampedBefore' = 'exited';
  const monitor = new ContainerLogsMonitor(
    client,
    async (input) => {
      calls.push({
        containerId: input.containerId,
        afterSequence: input.afterSequence,
        beforeSequence: input.beforeSequence,
        limit: input.limit,
      });
      if (mode === 'exited') {
        return {
          containerId: input.containerId,
          sessionId: 'clog-exit',
          active: false,
          status: 'available',
          unavailableReason: null,
          streamError: null,
          entries: makeEntries(1, 2),
          firstRetainedSequence: 1,
          lastSequence: 2,
          hasMoreBefore: false,
          gapBeforeCursor: false,
          retainedBytes: 64,
          maxBytes: 1_048_576,
          droppedLines: 0,
          droppedBytes: 0,
          truncatedLines: 0,
          redactedCount: 0,
        };
      }
      if (mode === 'pausedOverflow') {
        if (calls.filter((c) => c.containerId === input.containerId).length === 1) {
          return {
            containerId: input.containerId,
            sessionId: 'clog-live',
            active: true,
            status: 'available',
            unavailableReason: null,
            streamError: null,
            entries: makeEntries(1, 2_000),
            firstRetainedSequence: 1,
            lastSequence: 2_000,
            hasMoreBefore: false,
            gapBeforeCursor: false,
            retainedBytes: 20_000,
            maxBytes: 1_048_576,
            droppedLines: 0,
            droppedBytes: 0,
            truncatedLines: 0,
            redactedCount: 0,
          };
        }
        if (input.afterSequence === 2_000) {
          return {
            containerId: input.containerId,
            sessionId: 'clog-live',
            active: true,
            status: 'available',
            unavailableReason: null,
            streamError: null,
            entries: makeEntries(2_001, 2_300),
            firstRetainedSequence: 1,
            lastSequence: 2_500,
            hasMoreBefore: false,
            gapBeforeCursor: false,
            retainedBytes: 25_000,
            maxBytes: 1_048_576,
            droppedLines: 0,
            droppedBytes: 0,
            truncatedLines: 0,
            redactedCount: 0,
          };
        }
        return {
          containerId: input.containerId,
          sessionId: 'clog-live',
          active: true,
          status: 'available',
          unavailableReason: null,
          streamError: null,
          entries: makeEntries(2_201, 2_500),
          firstRetainedSequence: 1,
          lastSequence: 2_500,
          hasMoreBefore: true,
          gapBeforeCursor: false,
          retainedBytes: 25_000,
          maxBytes: 1_048_576,
          droppedLines: 0,
          droppedBytes: 0,
          truncatedLines: 0,
          redactedCount: 0,
        };
      }

      if (input.beforeSequence !== undefined) {
        return {
          containerId: input.containerId,
          sessionId: 'clog-cap',
          active: false,
          status: 'available',
          unavailableReason: null,
          streamError: null,
          entries: makeEntries(401, 500),
          firstRetainedSequence: 1,
          lastSequence: 2_400,
          hasMoreBefore: true,
          gapBeforeCursor: false,
          retainedBytes: 24_000,
          maxBytes: 1_048_576,
          droppedLines: 0,
          droppedBytes: 0,
          truncatedLines: 0,
          redactedCount: 0,
        };
      }
      return {
        containerId: input.containerId,
        sessionId: 'clog-cap',
        active: false,
        status: 'available',
        unavailableReason: null,
        streamError: null,
        entries: makeEntries(501, 2_400),
        firstRetainedSequence: 1,
        lastSequence: 2_400,
        hasMoreBefore: true,
        gapBeforeCursor: false,
        retainedBytes: 19_000,
        maxBytes: 1_048_576,
        droppedLines: 0,
        droppedBytes: 0,
        truncatedLines: 0,
        redactedCount: 0,
      };
    },
    clock,
  );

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

  // 1. Exited container completely parks AttentionPoll (0 pending timers)
  monitor.setAttention('focused');
  monitor.setTarget({ containerId: 'eeee00000000', enabled: true });
  await advance(0);
  expect(queue.size).toBe(0);
  expect(calls.length).toBe(1);

  // 2. Paused overflow freezes at 2000 entries; resuming triggers tail resync without afterSequence
  mode = 'pausedOverflow';
  monitor.setTarget({ containerId: sampleDetail.id, enabled: true, paused: true });
  await advance(0);
  await advance(1_000);
  const pausedSnap = client.getQueryData<ContainerLogs>(containerLogsKey(sampleDetail.id))!;
  expect(pausedSnap.entries.length).toBe(2_000);
  expect(pausedSnap.entries[1_999].sequence).toBe(2_000);
  expect(pausedSnap.lastSequence).toBe(2_500);

  monitor.setTarget({ containerId: sampleDetail.id, enabled: true, paused: false });
  await advance(1_000);
  const resyncCall = calls[calls.length - 1];
  expect(resyncCall.afterSequence).toBeUndefined();
  const resumedSnap = client.getQueryData<ContainerLogs>(containerLogsKey(sampleDetail.id))!;
  expect(resumedSnap.entries[resumedSnap.entries.length - 1].sequence).toBe(2_500);

  // 3. loadEarlier clamps limit to remaining 2000-entry capacity (1900 cached -> limit 100)
  mode = 'clampedBefore';
  monitor.setTarget({ containerId: 'cccc00000000', enabled: true });
  await advance(2_000);
  await monitor.loadEarlier();
  const earlierCall = calls[calls.length - 1];
  expect(earlierCall.beforeSequence).toBe(501);
  expect(earlierCall.limit).toBe(100);
  const capped = client.getQueryData<ContainerLogs>(containerLogsKey('cccc00000000'))!;
  expect(capped.entries.length).toBe(2_000);
  expect(capped.entries[0].sequence).toBe(401);

  monitor.reset();
  client.clear();
});
