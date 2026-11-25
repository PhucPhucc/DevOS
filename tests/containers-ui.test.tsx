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
import { routes } from '../src/app/navigation';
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
import type { ContainerDetail, ContainerInventorySnapshot } from '../src/ipc/containers';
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

test('navigation includes Containers before Settings with 6 routes', () => {
  expect(routes.map((r) => r.to)).toEqual([
    '/',
    '/workspace',
    '/services',
    '/system',
    '/containers',
    '/settings',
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
  expect(html).not.toContain('api-server');
});

test('renders Compose groups, linked workspace project, standalone group, and secret-free inspector', () => {
  const html = render();
  expect(html).toContain('Docker 28.1.0 · System socket');
  expect(html).toContain('Compose · web-stack (1)');
  expect(html).toContain('Standalone containers (1)');
  expect(html).toContain('Open web-stack in Workspace');
  expect(html).toContain('/workspace?project=proj-1');
  expect(html).toContain('127.0.0.1:3000→3000/tcp');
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
