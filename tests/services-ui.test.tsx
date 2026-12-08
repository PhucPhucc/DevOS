import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { MutationObserver, QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { observeWindowAttention } from '../src/app/window-attention';
import { resolveLogScrollContainer } from '../src/components/ui/log-viewer';
import {
  emptyFeed, listenerKey, ListenerMonitor, processKey, type Feed,
} from '../src/features/services/listener-monitor';
import { ServicesScreen } from '../src/features/services/services-page';
import {
  describeServiceHealth,
  formatForceStopFeedback,
  formatRunStateBadge,
  formatServiceHealthBadge,
  formatServiceMutationFeedback,
  hasSkippedTailEntries,
  hasTrackedSubdirectoryMismatch,
  isNameOnlyServiceEdit,
  matchesTrackedScriptCommand,
  MAX_CLIENT_LOG_ENTRIES,
  mergeServiceRunLogs,
  purgeServiceLogsForService,
  safeLogText,
  serviceDefinitionsQuery,
  ServiceRunLogsMonitor,
  serviceRunLogsKey,
  serviceRunLogsStatusKey,
  serviceRunsKey,
  ServiceRunsMonitor,
  serviceRunsStatusKey,
  sliceRenderedLogWindow,
  startServiceMutationOptions,
  upsertServiceDefinition,
  upsertServiceRun,
  upsertServiceRunLogs,
  type ServiceRunLogsStatus,
  type ServiceRunsStatus,
} from '../src/features/services/services-data';
import { workspaceMutationOptions } from '../src/features/workspace/workspace-data';
import type { ListenerRow, ListenerSnapshot, ProcessSnapshot } from '../src/ipc/listeners';
import type {
  GetServiceRunLogsInput,
  ServiceDefinition,
  ServiceLogEntry,
  ServiceRun,
  ServiceRunHealth,
  ServiceRunList,
  ServiceRunLogs,
} from '../src/ipc/services';
import type { Project } from '../src/ipc/workspace';

const stamp = '2026-11-23T00:00:00.000Z';
const sources = ['tcp4', 'tcp6', 'udp4', 'udp6'] as const;
const socket: ListenerRow = {
  id: 'tcp6:41::::8443', inode: '41', protocol: 'tcp', addressFamily: 'ipv6', localAddress: '::',
  localPort: 8443, isWildcard: true, ownerUid: 1000, ownerScope: 'mine', ownerIssue: null, socketIdentityIssue: null,
};

function inventory(listeners: ListenerRow[] = [socket], sampledAt = stamp): ListenerSnapshot {
  return {
    sampledAt, listeners, issues: [],
    tables: sources.map((source) => ({
      source, status: 'complete', observedCount: source === 'tcp6' ? listeners.length : 0,
    })),
  };
}

function ready<T>(latest: T): Feed<T> {
  return { ...emptyFeed, active: true, latest, lastUsable: latest };
}

function fakeClock() {
  let elapsed = 0;
  const timers = new Map<() => void, number>();
  return {
    elapsed: () => elapsed,
    schedule(task: () => void, delay: number) {
      timers.set(task, elapsed + delay);
      return () => { timers.delete(task); };
    },
    step(ms: number) {
      elapsed += ms;
      for (const [task, due] of timers) {
        if (due > elapsed) continue;
        timers.delete(task);
        task();
      }
    },
    pending: () => timers.size,
  };
}

async function settle() {
  await Promise.resolve();
  await Promise.resolve();
}

test('visible and focused Services schedules endpoints and process attribution independently', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const calls: { endpoints: number[]; owners: number[] } = { endpoints: [], owners: [] };
  const monitor = new ListenerMonitor(client, {
    endpoints: async () => {
      calls.endpoints.push(time.elapsed());
      return inventory([socket], new Date(time.elapsed()).toISOString());
    },
    owners: async () => {
      calls.owners.push(time.elapsed());
      return { sampledAt: new Date(time.elapsed()).toISOString(), processes: [], issues: [] };
    },
  }, time);
  const webview = new EventTarget() as Window;
  const document = Object.assign(new EventTarget(), { visibilityState: 'hidden', hasFocus: () => true }) as Document;
  const unbind = observeWindowAttention(monitor.setAttention, document, webview);

  time.step(8_000);
  expect(calls).toEqual({ endpoints: [], owners: [] });
  Object.assign(document, { visibilityState: 'visible' });
  document.dispatchEvent(new Event('visibilitychange'));
  time.step(0);
  const first = monitor.refreshPorts();
  expect(monitor.refreshPorts()).toBe(first);
  await first;
  await settle();
  for (let index = 0; index < 5; index++) {
    time.step(2_000);
    await settle();
  }
  expect(calls).toEqual({ endpoints: [8_000, 10_000, 12_000, 14_000, 16_000, 18_000], owners: [8_000, 18_000] });

  webview.dispatchEvent(new Event('blur'));
  time.step(4_999);
  expect(calls.endpoints).toHaveLength(6);
  time.step(1);
  await settle();
  expect(calls.owners).toHaveLength(2);
  expect(calls.endpoints).toHaveLength(7);
  expect(time.pending()).toBe(1);
  webview.dispatchEvent(new Event('focus'));
  time.step(0);
  await settle();
  expect(calls.owners).toHaveLength(3);
  expect(calls.endpoints).toHaveLength(7);
  unbind();
  time.step(20_000);
  expect(calls.owners).toHaveLength(3);
  expect(time.pending()).toBe(0);
});

test('a process result arriving after Services loses attention is discarded', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  let complete!: (value: ProcessSnapshot) => void;
  const monitor = new ListenerMonitor(client, {
    endpoints: async () => inventory(),
    owners: () => new Promise((resolve) => { complete = resolve; }),
  }, time);
  monitor.setAttention('focused');
  time.step(0);
  await settle();
  monitor.setAttention('hidden');
  complete({ sampledAt: stamp, processes: [], issues: [] });
  await settle();
  expect(client.getQueryData<Feed<ProcessSnapshot>>(processKey)?.latest).toBeNull();
  expect(time.pending()).toBe(0);
});

test('verified project and process labels survive endpoint refreshes, pause, and attribution failure', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const endpointReads: number[] = [];
  const ownerReads: number[] = [];
  let rejectAttribution!: (reason: unknown) => void;
  const monitor = new ListenerMonitor(client, {
    endpoints: async () => {
      endpointReads.push(time.elapsed());
      return inventory([socket], new Date(time.elapsed()).toISOString());
    },
    owners: () => {
      ownerReads.push(time.elapsed());
      if (ownerReads.length > 1) return new Promise((_, reject) => { rejectAttribution = reject; });
      return Promise.resolve({ sampledAt: stamp, issues: [], processes: [
        { id: socket.id, pid: 990, processName: 'verified-dev-server', issue: null, projectId: 'p1', projectMatchReason: null },
      ] });
    },
  }, time);
  function expectAttribution(status: 'Resolved' | 'Last verified') {
    const markup = renderToStaticMarkup(<ServicesScreen projects={new Map([['p1', 'Verified project']])}
      endpoints={client.getQueryData(listenerKey) ?? emptyFeed} owners={client.getQueryData(processKey) ?? emptyFeed}
      initialMode={{ kind: 'socket', socketId: socket.id }}
      refresh={monitor.refreshPorts} />);
    expect(markup).toContain('<span>Verified project</span>');
    expect(markup).toContain('<td data-column="process">verified-dev-server</td>');
    expect(markup).toContain('<dt>Process</dt><dd>verified-dev-server · PID 990</dd>');
    expect(markup).toContain('<dt>Attribution</dt><dd>Verified project</dd>');
    expect(markup).toContain('<dt>Process status</dt><dd>' + status + '</dd>');
  }

  monitor.setAttention('focused');
  time.step(0);
  await settle();
  expectAttribution('Resolved');
  for (let index = 0; index < 2; index++) {
    time.step(2_000);
    expectAttribution('Resolved');
    await settle();
    expectAttribution('Resolved');
  }
  expect(endpointReads).toEqual([0, 2_000, 4_000]);
  expect(ownerReads).toEqual([0]);

  monitor.setAttention('unfocused');
  time.step(5_000);
  await settle();
  expectAttribution('Last verified');
  expect(endpointReads).toEqual([0, 2_000, 4_000, 9_000]);
  expect(ownerReads).toEqual([0]);

  monitor.setAttention('focused');
  time.step(0);
  expectAttribution('Last verified');
  rejectAttribution({ code: 'TIMEOUT', message: 'Attribution timed out.', retryable: true });
  await settle();
  time.step(2_000);
  await settle();
  expectAttribution('Last verified');
  expect(ownerReads).toEqual([0, 9_000]);
  monitor.setAttention('hidden');
  client.clear();
});

test('projects lead the list and exact-port search exposes collapsed matches with a reason', () => {
  const outside: ListenerRow = {
    ...socket, id: 'tcp4:52:127.0.0.1:3000', inode: '52', addressFamily: 'ipv4',
    localAddress: '127.0.0.1', localPort: 3000, isWildcard: false,
  };
  const unknown: ListenerRow = {
    ...socket, id: 'udp4:53:0.0.0.0:5353', inode: '53', protocol: 'udp', addressFamily: 'ipv4',
    localAddress: '0.0.0.0', localPort: 5353, ownerUid: null, ownerScope: 'unknown', ownerIssue: 'PERMISSION_DENIED',
  };
  const endpoints = ready(inventory([socket, outside, unknown]));
  const owners = ready<ProcessSnapshot>({
    sampledAt: stamp, issues: [],
    processes: [
      { id: socket.id, pid: 990, processName: 'now-listening', issue: null, projectId: 'p1', projectMatchReason: null },
      { id: outside.id, pid: 991, processName: 'outside', issue: null, projectId: null, projectMatchReason: 'OUTSIDE_REGISTERED_PROJECTS' },
      { id: 'udp4:42:0.0.0.0:5353', pid: 992, processName: 'old-port-process', issue: null, projectId: 'p1', projectMatchReason: null },
    ],
  });
  const render = (search = '', initialMode?: { kind: 'socket'; socketId: string }) => renderToStaticMarkup(<ServicesScreen
    endpoints={endpoints} owners={owners} projects={new Map([['p1', 'My workspace']])}
    search={search} initialMode={initialMode} refresh={async () => {}} />);
  const defaultMarkup = render();
  expect(defaultMarkup).not.toContain('<aside class="inspector-pane"');
  expect(defaultMarkup).not.toContain('class="services-sampling"');
  expect(defaultMarkup).not.toContain('<section class="services-listeners"');
  expect(defaultMarkup).toContain('<th scope="col" data-column="port">Port</th>');
  expect(defaultMarkup).toContain('<th scope="col" data-column="process">Process</th>');
  expect(defaultMarkup).toContain('<th scope="col" data-column="scope">Project / Scope</th>');
  expect(defaultMarkup).toContain('<th scope="col" data-column="exposure">Exposure</th>');
  expect(defaultMarkup).not.toContain('<th scope="col" data-column="protocol">');
  expect(defaultMarkup).not.toContain('<th scope="col" data-column="reach">');

  const markup = render('', { kind: 'socket', socketId: socket.id });
  expect(markup).toContain('3 listening sockets');
  expect(markup).toContain('Project dev servers');
  expect(markup).toContain('My workspace');
  expect(markup).toContain('Reachable on the network');
  expect(markup).toContain('This computer only');
  expect(markup).toContain('Not inside a registered project');
  expect(markup).toContain('Socket UID unavailable');
  expect(markup).toContain('Technical details');
  expect(markup).toContain('Socket inode');
  expect(markup).toContain('aria-current="true"><span class="socket-port-cell"><span class="tabular">Port 8443');
  expect(markup.match(/<aside class="inspector-pane"/g)).toHaveLength(1);
  expect(markup).not.toContain('service-port-details');
  expect(markup).not.toContain('old-port-process');
  expect(markup.match(/<details class="services-group">/g)).toHaveLength(2);
  expect(markup).toContain('docker-proxy');
  expect(markup).toContain('Flatpak');

  const matchingClosed = render('3000');
  expect(matchingClosed).not.toContain('<aside class="inspector-pane"');
  expect(matchingClosed).toContain('Port 3000');

  const matching = render('3000', { kind: 'socket', socketId: outside.id });
  expect(matching).toContain('<details class="services-group" open="">');
  expect(matching).toContain('1 matching socket');
  expect(matching).toContain('Port 3000');
  expect(matching).toContain('aria-current="true"><span class="socket-port-cell"><span class="tabular">Port 3000');
  expect(matching).not.toContain('Port 8443');
  expect(render('300')).toContain('No listening sockets on that port');
});

test('empty, partial and unavailable reads stay distinct and failed samples preserve the old timestamp', () => {
  const render = (endpoints: Feed<ListenerSnapshot>) => renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}} />,
  );
  expect(render({ ...emptyFeed, active: true })).toContain('Loading listening ports');
  expect(render(ready(inventory([])))).toContain('No listening ports in the last sample');
  const partial = inventory();
  partial.tables[1] = { source: 'tcp6', status: 'partial', observedCount: 1 };
  partial.issues = [{ source: 'tcp6', code: 'LIMIT_REACHED', affectedCount: 1 }];
  expect(render(ready(partial))).toContain('Partial listener inventory');

  const denied = inventory([], '2026-11-23T00:00:02.000Z');
  denied.tables = sources.map((source) => ({ source, status: 'unavailable', observedCount: null }));
  denied.issues = [{ source: 'tcp6', code: 'PERMISSION_DENIED', affectedCount: 1 }];
  const markup = render({ ...ready(partial), latest: denied });
  expect(markup).toContain('Stale · Listener data unavailable');
  expect(markup).toContain(`dateTime="${stamp}"`);
  expect(markup).not.toContain('No listening ports in the last sample');
});

test('an empty exact-port result preserves unknown coverage and invalid input', () => {
  const render = (search: string) => renderToStaticMarkup(<ServicesScreen
    endpoints={{ ...emptyFeed, active: true }} owners={emptyFeed} refresh={async () => {}} search={search} />);
  expect(render('3000')).toContain('No verified matches to display');
  expect(render('3000')).not.toContain('0 matching sockets');
  expect(render('3000')).not.toContain('No listening sockets on that port');
  const invalid = render('65536');
  expect(invalid).toContain('Enter a port from 1 to 65535.');
  expect(invalid).toContain('aria-invalid="true"');
  expect(invalid).toContain('aria-describedby="port-search-status"');
  expect(invalid).toContain('id="port-search-status" class="sr-only" role="status"');
});

test('in-flight automatic listener and process reads leave manual refresh idle', () => {
  const markup = renderToStaticMarkup(<ServicesScreen endpoints={{ ...emptyFeed, active: true, fetching: true }}
    owners={{ ...emptyFeed, active: true, fetching: true }} refresh={async () => {}} />);
  expect(markup).toContain('data-workbench-refresh');
  expect(markup).toContain('aria-keyshortcuts="Control+r"');
  expect(markup).not.toContain('data-refreshing');
  expect(markup).not.toContain('aria-busy');
});

test('the endpoint cache preserves its last usable sample through a typed read failure', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const monitor = new ListenerMonitor(client, {
    endpoints: async () => {
      if (time.elapsed() >= 2_000) throw { code: 'TIMEOUT', message: 'Sample timed out.', retryable: true };
      return inventory();
    },
    owners: async () => ({ sampledAt: stamp, processes: [], issues: [] }),
  }, time);
  monitor.setAttention('focused');
  time.step(0);
  await monitor.refreshPorts();
  time.step(2_000);
  await monitor.refreshPorts();
  const data = client.getQueryData<Feed<ListenerSnapshot>>(listenerKey);
  expect(data?.failure?.code).toBe('TIMEOUT');
  expect(data?.lastUsable?.sampledAt).toBe(stamp);
  monitor.setAttention('hidden');
});

const fixtureProject: Project = {
  id: 'p1',
  canonicalPath: '/tmp/web-app',
  name: 'web-app',
  createdAt: stamp,
  rootState: 'available',
  canReverify: false,
  manifests: ['package.json'],
};

const baseService: ServiceDefinition = {
  id: 's1',
  projectId: 'p1',
  projectName: 'web-app',
  name: 'Frontend',
  executable: 'bun',
  resolvedExecutable: '/usr/bin/bun',
  args: ['run', 'dev'],
  relativeCwd: '',
  verifiedCwd: '/tmp/web-app',
  healthUrl: 'http://127.0.0.1:5173',
  manifestSource: 'package.json',
  manifestScriptName: 'dev',
  approvedScriptPreview: 'vite --port 5173',
  approvalStatus: 'approved',
  approvedAt: stamp,
  createdAt: stamp,
  updatedAt: stamp,
  scriptDrift: null,
  envPreview: { passedNames: ['HOME', 'PATH'], filteredCount: 3 },
};

test('owned services render loading, error, empty, approved, drift, and unavailable states truthfully', () => {
  const endpoints = ready(inventory([]));
  expect(renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ isPending: true }} />,
  )).toContain('Loading service definitions');

  expect(renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ error: 'Storage busy', onRetry: () => {} }} />,
  )).toContain('Storage busy');

  expect(renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [] }} />,
  )).toContain('No service definitions yet');

  const approvedMasterMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [baseService] }} />,
  );
  expect(approvedMasterMarkup).toContain('class="view-tabs"');
  expect(approvedMasterMarkup).toContain('Owned services');
  expect(approvedMasterMarkup).toContain('Listening ports');
  expect(approvedMasterMarkup).not.toContain('<aside class="inspector-pane"');
  expect(approvedMasterMarkup).not.toContain('class="services-sampling"');
  expect(approvedMasterMarkup).not.toContain('data-column="cwd"');
  expect(approvedMasterMarkup).not.toContain('data-column="approval"');
  expect(approvedMasterMarkup).not.toContain('>Approved<');
  expect(approvedMasterMarkup).toContain('Stopped');
  expect(approvedMasterMarkup).toContain('aria-label="Start Frontend"');

  const approvedMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [baseService] }} initialMode={{ kind: 'service', serviceId: 's1' }} />,
  );
  expect(approvedMarkup).toContain('Owned services');
  expect(approvedMarkup).toContain('Approved');
  expect(approvedMarkup).toContain('Stopped');
  expect(approvedMarkup).toContain('aria-label="Start Frontend"');
  expect(approvedMarkup).toContain('/usr/bin/bun');
  expect(approvedMarkup).toContain('<details class="service-env-section inspector-disclosure" aria-label="Passed environment variable names">');
  expect(approvedMarkup).not.toContain('<details class="service-env-section inspector-disclosure" aria-label="Passed environment variable names" open=""');
  expect(approvedMarkup).toContain('HOME, PATH');
  expect(approvedMarkup).toContain('2 passed · 3 filtered');
  expect(approvedMarkup).not.toContain('Running');

  const driftService: ServiceDefinition = {
    ...baseService,
    approvalStatus: 'scriptChanged',
    scriptDrift: { approvedScript: 'vite --port 5173', currentScript: 'vite --port 4000', previewIdentical: false },
  };
  const driftMasterMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [driftService] }} />,
  );
  expect(driftMasterMarkup).toContain('Script changed');
  const driftMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [driftService] }} initialMode={{ kind: 'service', serviceId: 's1' }} />,
  );
  expect(driftMarkup).toContain('Script changed');
  expect(driftMarkup).toContain('vite --port 5173');
  expect(driftMarkup).toContain('vite --port 4000');
  expect(driftMarkup).toContain('package.json scripts.dev and any predev/postdev lifecycle hooks');
  expect(driftMarkup).toContain('Review &amp; approve');

  const identicalPreviewDrift: ServiceDefinition = {
    ...baseService,
    approvalStatus: 'scriptChanged',
    scriptDrift: { approvedScript: 'echo long…', currentScript: 'echo long…', previewIdentical: true },
  };
  const identicalMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [identicalPreviewDrift] }} initialMode={{ kind: 'service', serviceId: 's1' }} />,
  );
  expect(identicalMarkup).toContain('1,024-character preview matches');

  const mismatchService: ServiceDefinition = {
    ...baseService,
    relativeCwd: 'apps/sub',
    verifiedCwd: '/tmp/web-app/apps/sub',
    approvalStatus: 'needsReview',
  };
  const mismatchMasterMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [mismatchService] }} />,
  );
  expect(mismatchMasterMarkup).toContain('Needs review');
  expect(mismatchMasterMarkup).toContain('apps/sub');
  const mismatchMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [mismatchService] }} initialMode={{ kind: 'service', serviceId: 's1' }} />,
  );
  expect(mismatchMarkup).toContain('Needs review');
  expect(mismatchMarkup).toContain('Edit to resolve');
  expect(mismatchMarkup).toContain('registered project root');
});

test('create service inspector renders package.json suggestions, manual form, and cancel feedback', () => {
  const endpoints = ready(inventory([]));
  const markup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [] }}
      projectChoices={[fixtureProject]}
      selectedFormProjectId="p1"
      formScripts={{
        data: {
          projectId: 'p1',
          status: 'available',
          runner: 'bun',
          runnerSource: 'lockfile',
          truncated: false,
          suggestions: [{
            scriptName: 'dev',
            scriptDisplayName: 'dev',
            scriptDisplay: 'vite --port 5173',
            scriptSha256: 'abc',
            suggestedExecutable: 'bun',
            suggestedArgs: ['run', 'dev'],
          }],
        },
      }}
      initialMode={{ kind: 'create', projectId: 'p1' }}
      mutationFeedback="Approval cancelled. Storage was left unchanged."
    />,
  );
  expect(markup).toContain('Add service definition');
  expect(markup).toContain('Suggested scripts');
  expect(markup).toContain('vite --port 5173');
  expect(markup).toContain('Review &amp; approve');
  expect(markup).toContain('Approval cancelled. Storage was left unchanged.');
});

test('tracked command detection and name-only edit helpers preserve approval boundaries', () => {
  expect(matchesTrackedScriptCommand('bun', ['run', 'dev'], 'dev')).toBe(true);
  expect(matchesTrackedScriptCommand('/usr/bin/pnpm', ['run', 'dev'], 'dev')).toBe(true);
  expect(matchesTrackedScriptCommand('sh', ['run', 'dev'], 'dev')).toBe(false);
  expect(matchesTrackedScriptCommand('bun', ['exec', 'dev'], 'dev')).toBe(false);
  expect(matchesTrackedScriptCommand('bun', ['run', '--workspaces'], '--workspaces')).toBe(false);
  expect(matchesTrackedScriptCommand('bun', ['run', '-e'], '-e')).toBe(false);
  expect(matchesTrackedScriptCommand('bun', ['run', 'dev\u202e'], 'dev\u202e')).toBe(false);

  expect(isNameOnlyServiceEdit(baseService, {
    name: 'Renamed',
    executable: 'bun',
    args: ['run', 'dev'],
    relativeCwd: '',
    healthUrl: 'http://127.0.0.1:5173',
    trackedScriptName: 'dev',
  })).toBe(true);

  expect(isNameOnlyServiceEdit(baseService, {
    name: 'Renamed',
    executable: 'bun',
    args: ['run', 'dev'],
    relativeCwd: 'apps/web',
    healthUrl: 'http://127.0.0.1:5173',
    trackedScriptName: 'dev',
  })).toBe(false);

  expect(hasTrackedSubdirectoryMismatch('dev', 'apps/sub')).toBe(true);
  expect(hasTrackedSubdirectoryMismatch('dev', '')).toBe(false);
  expect(hasTrackedSubdirectoryMismatch('dev', '.')).toBe(false);
  expect(hasTrackedSubdirectoryMismatch(null, 'apps/sub')).toBe(false);
});

test('name-only rename preserves drift badge and avoids misleading approval feedback', () => {
  const renamedDrift: ServiceDefinition = {
    ...baseService,
    name: 'Renamed Dev',
    approvalStatus: 'scriptChanged',
    scriptDrift: { approvedScript: 'vite --port 5173', currentScript: 'vite --port 4000', previewIdentical: false },
  };
  const feedback = formatServiceMutationFeedback({
    outcome: 'saved',
    definition: renamedDrift,
    approvalGranted: false,
  });
  expect(feedback).toEqual({ feedback: 'Service name saved. Existing approval status was preserved.' });
  expect(feedback.feedback).not.toContain('approved');

  const markup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={ready(inventory([]))}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [renamedDrift] }}
      mutationFeedback={feedback.feedback}
    />,
  );
  expect(markup).toContain('Service name saved. Existing approval status was preserved.');
  expect(markup).toContain('Script changed');
});

test('legacy project reverification prompts one-time Needs review re-approval and unavailable project status stays distinct', () => {
  const endpoints = ready(inventory([]));
  const legacyNeedsReview: ServiceDefinition = {
    ...baseService,
    approvalStatus: 'needsReview',
    approvedScriptPreview: 'vite --port 5173',
  };
  const needsReviewMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [legacyNeedsReview] }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(needsReviewMarkup).toContain('Needs review');
  expect(needsReviewMarkup).toContain('Review &amp; approve');
  expect(needsReviewMarkup).not.toContain('Edit to resolve');
  expect(needsReviewMarkup).toContain('project verification identity changed');
  expect(needsReviewMarkup).toContain('Previously approved script preview:');
  expect(needsReviewMarkup).toContain('vite --port 5173');

  const unavailableService: ServiceDefinition = {
    ...baseService,
    approvalStatus: 'projectUnavailable',
  };
  const unavailableMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [unavailableService] }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(unavailableMarkup).toContain('Project unavailable');
  expect(unavailableMarkup).toContain('could not be verified');
});

const baseRun: ServiceRun = {
  runId: '11111111-2222-4333-8444-555555555555',
  serviceId: 's1',
  state: 'running',
  startedAt: stamp,
  endedAt: null,
  exitCode: null,
  signal: null,
  outcomeReason: null,
  forceStopAvailable: false,
  stopRetryAvailable: false,
  escapedDescendantsWarning: false,
  health: null,
};

test('service lifecycle renders Start, Stop, Force stop, badges, timeout & escaped notices, history, and supervisor lock banner', () => {
  const endpoints = ready(inventory([]));

  expect(formatRunStateBadge(undefined)).toEqual({ label: 'Stopped', tone: 'neutral' });
  expect(formatRunStateBadge({ ...baseRun, state: 'starting' })).toEqual({ label: 'Starting…', tone: 'warning' });
  expect(formatRunStateBadge(baseRun)).toEqual({ label: 'Running', tone: 'success' });
  expect(formatRunStateBadge({ ...baseRun, state: 'stopping' })).toEqual({ label: 'Stopping…', tone: 'warning' });
  expect(formatRunStateBadge({ ...baseRun, state: 'exited', exitCode: 0 })).toEqual({ label: 'Exited (0)', tone: 'neutral' });
  expect(formatRunStateBadge({ ...baseRun, state: 'exited', exitCode: null, signal: 'SIGTERM', outcomeReason: 'stopped' })).toEqual({ label: 'Stopped (SIGTERM)', tone: 'neutral' });
  expect(formatRunStateBadge({ ...baseRun, state: 'failed', exitCode: 1 })).toEqual({ label: 'Failed', tone: 'danger' });
  expect(formatRunStateBadge({ ...baseRun, state: 'unknown' })).toEqual({ label: 'Unknown', tone: 'warning' });

  expect(formatForceStopFeedback({ outcome: 'cancelled' })).toContain('cancelled');
  expect(formatForceStopFeedback({ outcome: 'cancelled' })).not.toContain('SIGKILL');
  expect(
    formatForceStopFeedback({
      outcome: 'alreadyExited',
      run: { ...baseRun, state: 'exited', exitCode: 0, outcomeReason: 'stopped' },
    }),
  ).toContain('already exited');
  expect(
    formatForceStopFeedback({
      outcome: 'alreadyExited',
      run: { ...baseRun, state: 'stopping', outcomeReason: 'exited_pending_reconciliation' },
    }),
  ).toContain('finalizing exit status');
  expect(
    formatForceStopFeedback({
      outcome: 'signalSent',
      run: { ...baseRun, state: 'stopping', outcomeReason: 'sigkill_sent_cleanup_pending' },
    }),
  ).toContain('waiting for process group cleanup');
  expect(formatForceStopFeedback({ outcome: 'forced', run: { ...baseRun, state: 'failed', outcomeReason: 'force_stopped' } })).toContain('force-stopped');
  expect(formatForceStopFeedback({ outcome: 'forced', run: { ...baseRun, state: 'stopping', outcomeReason: 'sigkill_sent_cleanup_pending' } })).toContain('waiting for process group cleanup');
  expect(formatForceStopFeedback({ outcome: 'forced', run: { ...baseRun, state: 'unknown', outcomeReason: 'exit_status_unavailable' } })).toContain('final exit status could not be verified');

  const runningClosedMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
    />,
  );
  expect(runningClosedMarkup).toContain('1 active');
  expect(runningClosedMarkup).not.toContain('<aside class="inspector-pane"');

  const runningMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(runningMarkup).toContain('Running');
  expect(runningMarkup).toContain('aria-label="Stop Frontend"');
  expect(runningMarkup).toContain('Stop this service before editing or deleting its definition.');
  expect(runningMarkup).toContain('disabled="" title="Stop the active service run before editing."');
  expect(runningMarkup).toContain('disabled="" title="Stop the active service run before deleting."');
  expect(runningMarkup).toContain('Recent runs');
  expect(runningMarkup).toContain('11111111');

  // Active run stays surfaced over newer terminal history rows for the same or other services.
  const newerHistory: ServiceRun = {
    ...baseRun,
    runId: '99999999-2222-4333-8444-555555555555',
    state: 'exited',
    startedAt: '2099-01-01T00:00:00.000Z',
    endedAt: '2099-01-01T00:01:00.000Z',
    exitCode: 0,
  };
  const prioritizedMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [newerHistory, baseRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(prioritizedMarkup).toContain('Running');
  expect(prioritizedMarkup).toContain('aria-label="Stop Frontend"');

  const stoppingUncertainBeforeTimeout: ServiceRun = {
    ...baseRun,
    state: 'stopping',
    forceStopAvailable: false,
    outcomeReason: 'liveness_uncertain',
  };
  const uncertainEarlyMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [stoppingUncertainBeforeTimeout] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(uncertainEarlyMarkup).toContain('Process group liveness uncertain');
  expect(uncertainEarlyMarkup).toContain('waiting for the 5-second graceful stop deadline');
  expect(uncertainEarlyMarkup).not.toContain('aria-label="Force stop Frontend"');

  const stoppingTimeoutRun: ServiceRun = {
    ...baseRun,
    state: 'stopping',
    forceStopAvailable: true,
    escapedDescendantsWarning: true,
  };
  const forceStopMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [stoppingTimeoutRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(forceStopMarkup).toContain('Stopping…');
  expect(forceStopMarkup).toContain('aria-label="Force stop Frontend"');
  expect(forceStopMarkup).toContain('Graceful stop timed out');
  expect(forceStopMarkup).toContain('SIGKILL');
  expect(forceStopMarkup).toContain('Escaped descendants detected');
  expect(forceStopMarkup).toContain('setsid');

  // Retry Stop is surfaced when a signal could not be delivered (not queued Starting -> Stopping…).
  const retryStopRun: ServiceRun = {
    ...baseRun,
    state: 'stopping',
    stopRetryAvailable: true,
    forceStopAvailable: false,
    outcomeReason: 'stop_signal_failed',
  };
  const retryStopMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [retryStopRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(retryStopMarkup).toContain('aria-label="Retry Stop Frontend"');
  expect(retryStopMarkup).toContain('Retry Stop');
  expect(retryStopMarkup).toContain('Stop signal could not be sent');
  expect(retryStopMarkup).toContain('the previous stop signal could not be delivered');
  expect(retryStopMarkup).not.toContain('aria-label="Force stop Frontend"');
  expect(retryStopMarkup).not.toContain('Stopping…</button>');

  // Post-exec DB failure + signal failure also surfaces Retry Stop.
  const postExecRetryMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
      runs={{
        data: {
          supervisorAvailable: true,
          supervisorIssue: null,
          runs: [
            {
              ...retryStopRun,
              outcomeReason: 'post_exec_db_and_signal_failed',
            },
          ],
        },
      }}
    />,
  );
  expect(postExecRetryMarkup).toContain('aria-label="Retry Stop Frontend"');
  expect(postExecRetryMarkup).toContain('Stop signal could not be sent');

  // Pending AlreadyExited reconciles cleanly without claiming SIGKILL was sent.
  const reconcilingRun: ServiceRun = {
    ...baseRun,
    state: 'stopping',
    forceStopAvailable: false,
    stopRetryAvailable: false,
    outcomeReason: 'exited_pending_reconciliation',
  };
  const reconcilingMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [reconcilingRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(reconcilingMarkup).toContain('Reconciling exited service');
  expect(reconcilingMarkup).toContain('already exited before the stop signal could be sent');
  expect(reconcilingMarkup).not.toContain('SIGKILL was sent');
  expect(reconcilingMarkup).not.toContain('aria-label="Force stop Frontend"');
  expect(reconcilingMarkup).not.toContain('aria-label="Retry Stop Frontend"');

  // Pending SignalSent shows SIGKILL sent cleanup notice.
  const sigkillCleanupMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
      runs={{
        data: {
          supervisorAvailable: true,
          supervisorIssue: null,
          runs: [
            {
              ...baseRun,
              state: 'stopping',
              forceStopAvailable: false,
              stopRetryAvailable: false,
              outcomeReason: 'sigkill_sent_cleanup_pending',
            },
          ],
        },
      }}
    />,
  );
  expect(sigkillCleanupMarkup).toContain('Waiting for process group cleanup');
  expect(sigkillCleanupMarkup).toContain('SIGKILL was sent to the process group');

  const historyRun: ServiceRun = {
    ...baseRun,
    runId: 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee',
    state: 'unknown',
    endedAt: '2026-11-23T00:05:00.000Z',
    exitCode: null,
    signal: 'SIGKILL',
    outcomeReason: 'app_restarted',
    escapedDescendantsWarning: true,
  };
  const lockUnavailableMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
      runs={{
        data: {
          supervisorAvailable: false,
          supervisorIssue: 'Another DevOS instance owns this profile.',
          runs: [historyRun],
        },
      }}
    />,
  );
  expect(lockUnavailableMarkup).toContain('Another DevOS instance owns this profile.');
  expect(lockUnavailableMarkup).toContain('Unknown');
  expect(lockUnavailableMarkup).toContain('aaaaaaaa');
  expect(lockUnavailableMarkup).toContain('Signal SIGKILL');
  expect(lockUnavailableMarkup).toContain('DevOS restarted while this run was active');
  expect(lockUnavailableMarkup).toContain('aria-label="Start Frontend" disabled=""');

  const missingStatusMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
      runs={{
        data: {
          supervisorAvailable: true,
          supervisorIssue: null,
          runs: [
            {
              ...historyRun,
              signal: null,
              outcomeReason: 'exit_status_unavailable',
              escapedDescendantsWarning: false,
            },
          ],
        },
      }}
    />,
  );
  expect(missingStatusMarkup).toContain('Unknown');
  expect(missingStatusMarkup).toContain('Process group exited, but the leader exit status could not be verified.');
  expect(missingStatusMarkup).not.toContain('<dt>Exit code</dt>');
  expect(missingStatusMarkup).not.toContain('<dt>Signal</dt>');
  expect(missingStatusMarkup).not.toContain('Exit 0');
  expect(missingStatusMarkup).not.toContain('Signal 9');
});

test('startService rejection invalidates serviceRunsKey and triggers immediate runs refresh for rollback supervision', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const rollbackRun: ServiceRun = {
    ...baseRun,
    state: 'stopping',
    stopRetryAvailable: true,
    forceStopAvailable: false,
    outcomeReason: 'stop_signal_failed',
  };
  client.setQueryData<ServiceRunList>(serviceRunsKey, {
    supervisorAvailable: true,
    supervisorIssue: null,
    runs: [],
  });

  const invalidated: string[][] = [];
  const originalInvalidate = client.invalidateQueries.bind(client);
  client.invalidateQueries = ((filters?: { queryKey?: unknown }) => {
    if (Array.isArray(filters?.queryKey)) {
      invalidated.push(filters.queryKey.map(String));
    }
    return originalInvalidate(filters as Parameters<QueryClient['invalidateQueries']>[0]);
  }) as QueryClient['invalidateQueries'];

  let listRunsCalls = 0;
  const monitor = new ServiceRunsMonitor(
    client,
    async () => {
      listRunsCalls++;
      return { supervisorAvailable: true, supervisorIssue: null, runs: [rollbackRun] };
    },
    time,
  );
  monitor.setAttention('focused');
  time.step(0);
  await settle();
  expect(listRunsCalls).toBe(1);

  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  let capturedError = '';
  try {
    const spawnFailure = {
      code: 'SERVICE_SPAWN_FAILED',
      message: 'Service launch failed after starting.',
      retryable: true,
    };
    mockIPC((command) => {
      if (command === 'start_service') return Promise.reject(spawnFailure);
      throw new Error(`Unexpected command: ${command}`);
    });

    const observer = new MutationObserver(
      client,
      startServiceMutationOptions(client, monitor, {
        onError: (err) => {
          capturedError = err.message;
        },
      }),
    );

    await expect(observer.mutate('s1')).rejects.toEqual(spawnFailure);
    await settle();

    expect(capturedError).toBe(spawnFailure.message);
    expect(invalidated).toContainEqual(['services', 'runs']);
    expect(listRunsCalls).toBe(2);
    expect(client.getQueryData<ServiceRunList>(serviceRunsKey)?.runs).toEqual([rollbackRun]);
  } finally {
    clearMocks();
    monitor.setAttention('hidden');
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});

test('ServiceRunsMonitor polls listServiceRuns on focused/unfocused attention without calling listServiceDefinitions', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const runCalls: number[] = [];
  let defCalls = 0;
  client.setQueryDefaults(['services', 'definitions'], {
    queryFn: async () => {
      defCalls++;
      return { services: [] };
    },
  });

  const monitor = new ServiceRunsMonitor(
    client,
    async () => {
      runCalls.push(time.elapsed());
      return { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] };
    },
    time,
  );

  const webview = new EventTarget() as Window;
  const document = Object.assign(new EventTarget(), { visibilityState: 'hidden', hasFocus: () => true }) as Document;
  const unbind = observeWindowAttention(monitor.setAttention, document, webview);

  time.step(8_000);
  expect(runCalls).toEqual([]);
  expect(defCalls).toBe(0);

  Object.assign(document, { visibilityState: 'visible' });
  document.dispatchEvent(new Event('visibilitychange'));
  time.step(0);
  await settle();
  expect(runCalls).toEqual([8_000]);
  expect(client.getQueryData<ServiceRunList>(serviceRunsKey)?.runs).toEqual([baseRun]);

  time.step(2_000);
  await settle();
  time.step(2_000);
  await settle();
  expect(runCalls).toEqual([8_000, 10_000, 12_000]);

  webview.dispatchEvent(new Event('blur'));
  time.step(4_999);
  expect(runCalls).toEqual([8_000, 10_000, 12_000]);
  time.step(1);
  await settle();
  expect(runCalls).toEqual([8_000, 10_000, 12_000, 17_000]);
  expect(defCalls).toBe(0);

  unbind();
  time.step(20_000);
  expect(runCalls).toEqual([8_000, 10_000, 12_000, 17_000]);
  expect(time.pending()).toBe(0);

  // In-flight rejection stores failure while preserving last cached runs, and upsertServiceRun updates cache immediately
  let failRead!: (reason: unknown) => void;
  const failingMonitor = new ServiceRunsMonitor(
    client,
    () => new Promise((_, reject) => { failRead = reject; }),
    time,
  );
  failingMonitor.setAttention('focused');
  time.step(0);
  failRead({ code: 'UNAVAILABLE', message: 'Supervisor lock lost.', retryable: true });
  await settle();
  expect(client.getQueryData<ServiceRunsStatus>(serviceRunsStatusKey)?.failure?.message).toBe('Supervisor lock lost.');
  expect(client.getQueryData<ServiceRunList>(serviceRunsKey)?.runs).toEqual([baseRun]);
  failingMonitor.setAttention('hidden');

  const exitedRun: ServiceRun = { ...baseRun, state: 'exited', exitCode: 0, endedAt: '2026-11-23T00:01:00.000Z' };
  upsertServiceRun(client, exitedRun);
  expect(client.getQueryData<ServiceRunList>(serviceRunsKey)?.runs).toEqual([exitedRun]);
  client.clear();
});

function makeLogEntry(sequence: number, overrides: Partial<ServiceLogEntry> = {}): ServiceLogEntry {
  return {
    sequence,
    timestamp: '2026-11-25T12:34:56.000Z',
    stream: 'stdout',
    text: `line ${sequence}`,
    truncated: false,
    redacted: false,
    ...overrides,
  };
}

function makeRunLogs(overrides: Partial<ServiceRunLogs> = {}): ServiceRunLogs {
  const entries = overrides.entries ?? [];
  return {
    serviceId: 's1',
    runId: baseRun.runId,
    status: 'available',
    unavailableReason: null,
    entries,
    firstRetainedSequence: entries.length > 0 ? entries[0].sequence : null,
    lastSequence: entries.length > 0 ? entries[entries.length - 1].sequence : 0,
    hasMoreBefore: false,
    gapBeforeCursor: false,
    retainedBytes: entries.length * 16,
    maxBytes: 1_048_576,
    droppedLines: 0,
    droppedBytes: 0,
    truncatedLines: 0,
    redactedCount: 0,
    ...overrides,
  };
}

test('ServiceInspector Logs tab renders truthful states, stream badges, bounded 300-line window, banners, and bidi escaping', () => {
  const endpoints = ready(inventory([]));

  expect(safeLogText('ok\tindent\x1b[31mred\u202esrc')).toBe('ok\tindent\\u{1b}[31mred\\u{202e}src');

  // No runs recorded yet
  const noRunsMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [] } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs' }}
    />,
  );
  expect(noRunsMarkup).toContain('data-layout="fill"');
  expect(noRunsMarkup).toContain('role="log"');
  expect(noRunsMarkup).toContain('aria-live="off"');
  expect(noRunsMarkup).toContain('No runs recorded yet. Start this service to capture stdout and stderr.');
  expect(noRunsMarkup).toContain('In-memory only (1 MiB/run) · Redaction is best-effort; avoid logging secrets.');

  // Loading state
  const loadingMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      logs={{}}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs' }}
    />,
  );
  expect(loadingMarkup).toContain('Loading run logs…');
  expect(loadingMarkup).toContain('aria-label="Select service run"');

  // Active empty vs terminal empty
  const activeEmptyMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      logs={{ snapshotsByRunId: { [baseRun.runId]: makeRunLogs({ entries: [] }) } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs' }}
    />,
  );
  expect(activeEmptyMarkup).toContain('No log output yet. Waiting for stdout or stderr…');
  expect(activeEmptyMarkup).toContain('Following');

  const exitedRun: ServiceRun = {
    ...baseRun,
    state: 'exited',
    exitCode: 0,
    endedAt: '2026-11-25T12:35:00.000Z',
  };
  const terminalEmptyMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [exitedRun] } }}
      logs={{ snapshotsByRunId: { [exitedRun.runId]: makeRunLogs({ entries: [] }) } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs' }}
    />,
  );
  expect(terminalEmptyMarkup).toContain('This run exited without writing to stdout or stderr.');
  expect(terminalEmptyMarkup).not.toContain('Following');

  // Unavailable reasons never claim "No log output"
  const unavailableCases = [
    ['evicted', 'evicted after reaching the in-memory retention limit'],
    ['previousSession', 'current DevOS session only'],
    ['leftRunning', 'left running outside DevOS'],
    ['supervisorUnavailable', 'while the service supervisor is inactive'],
  ] as const;
  for (const [reason, expectedSnippet] of unavailableCases) {
    const unavailableMarkup = renderToStaticMarkup(
      <ServicesScreen
        endpoints={endpoints}
        owners={emptyFeed}
        refresh={async () => {}}
        services={{ data: [baseService] }}
        runs={{ data: { supervisorAvailable: reason !== 'supervisorUnavailable', supervisorIssue: null, runs: [exitedRun] } }}
        logs={{
          snapshotsByRunId: {
            [exitedRun.runId]: makeRunLogs({
              status: 'unavailable',
              unavailableReason: reason,
              entries: [],
              firstRetainedSequence: null,
              lastSequence: 0,
            }),
          },
        }}
        initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs' }}
      />,
    );
    expect(unavailableMarkup).toContain(expectedSnippet);
    expect(unavailableMarkup).not.toContain('No log output');
    expect(unavailableMarkup).not.toContain('exited without writing');
  }

  // 450 cached lines render only the bounded 300-line DOM window, plus banners, stream tags, selectable text, and live-run switch notice
  const olderRun: ServiceRun = {
    ...baseRun,
    runId: '22222222-2222-4333-8444-555555555555',
    state: 'failed',
    exitCode: 1,
    startedAt: '2026-11-23T00:00:00.000Z',
    endedAt: '2026-11-23T00:01:00.000Z',
  };
  const liveNewerRun: ServiceRun = {
    ...baseRun,
    runId: '33333333-2222-4333-8444-555555555555',
    state: 'running',
    startedAt: '2026-11-25T12:00:00.000Z',
  };
  const manyEntries = Array.from({ length: 450 }, (_, idx) =>
    makeLogEntry(idx + 1, {
      stream: idx === 449 ? 'stderr' : 'stdout',
      text: idx === 449 ? 'Fatal: bind EADDRINUSE \u202e127.0.0.1:5173' : `tick ${idx + 1}`,
      truncated: idx === 449,
      redacted: idx === 448,
    }),
  );
  const richSnapshot = makeRunLogs({
    runId: olderRun.runId,
    entries: manyEntries,
    firstRetainedSequence: 13,
    lastSequence: 450,
    hasMoreBefore: true,
    gapBeforeCursor: true,
    droppedLines: 12,
    droppedBytes: 2_048,
    truncatedLines: 1,
    redactedCount: 2,
  });

  const richMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [liveNewerRun, olderRun] } }}
      logs={{
        snapshotsByRunId: { [olderRun.runId]: richSnapshot },
        error: 'Temporary read glitch',
      }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs', logRunId: olderRun.runId }}
    />,
  );
  expect(richMarkup).toContain('Active run in progress');
  expect(richMarkup).toContain('Switch to live run');
  expect(richMarkup).toContain('Stale · Temporary read glitch');
  expect(richMarkup).toContain('12 earlier lines (2.0 KiB) dropped — bounded to 1.0 MiB per run.');
  expect(richMarkup).toContain('Output flood exceeded poll window; showing latest retained tail.');
  expect(richMarkup).toContain('1 overlong line truncated at 4 KiB.');
  expect(richMarkup).toContain('[line truncated]');
  expect(richMarkup).toContain('(2 redacted)');
  expect(richMarkup).toContain('Showing latest 300 of 450 cached lines');
  expect(richMarkup).toContain('Show 150 earlier');
  expect(richMarkup).toContain('data-stream="stderr">ERR</span>');
  expect(richMarkup).toContain('class="log-line-text selectable"');
  expect(richMarkup).toContain('Fatal: bind EADDRINUSE \\u{202e}127.0.0.1:5173');
  expect(richMarkup).not.toContain('>tick 1<');
  expect(richMarkup).toContain('>tick 449<');

  // Pausing Follow freezes the visible 300-line window so incoming tail polls never shift lines under selection
  const initial350 = Array.from({ length: 350 }, (_, idx) => makeLogEntry(idx + 1));
  const pausedAt350 = sliceRenderedLogWindow(initial350, {
    renderLimit: 300,
    follow: false,
    pausedEndSeq: 350,
    seenSeq: 350,
    latestAvailableSequence: 350,
  });
  expect(pausedAt350.shown[0].sequence).toBe(51);
  expect(pausedAt350.shown[pausedAt350.shown.length - 1].sequence).toBe(350);
  expect(pausedAt350.hiddenEarlierCount).toBe(50);
  expect(pausedAt350.unreadBelow).toBe(0);

  const afterIncomingPoll = Array.from({ length: 375 }, (_, idx) => makeLogEntry(idx + 1));
  const stillPaused = sliceRenderedLogWindow(afterIncomingPoll, {
    renderLimit: 300,
    follow: false,
    pausedEndSeq: 350,
    seenSeq: 350,
    latestAvailableSequence: 375,
  });
  expect(stillPaused.shown.map((e) => e.sequence)).toEqual(pausedAt350.shown.map((e) => e.sequence));
  expect(stillPaused.hiddenEarlierCount).toBe(50);
  expect(stillPaused.unreadBelow).toBe(25);

  const expandedWhilePaused = sliceRenderedLogWindow(afterIncomingPoll, {
    renderLimit: 600,
    follow: false,
    pausedEndSeq: 350,
    seenSeq: 350,
    latestAvailableSequence: 375,
  });
  expect(expandedWhilePaused.shown[0].sequence).toBe(1);
  expect(expandedWhilePaused.shown[expandedWhilePaused.shown.length - 1].sequence).toBe(350);
  expect(expandedWhilePaused.hiddenEarlierCount).toBe(0);
  expect(expandedWhilePaused.unreadBelow).toBe(25);
});

test('ServiceRunLogsMonitor polls 1000ms focused / 5000ms unfocused, merges cursors & wraps, loads earlier, and drains once on exit', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const calls: { at: number; input: GetServiceRunLogsInput }[] = [];

  const monitor = new ServiceRunLogsMonitor(
    client,
    async (input) => {
      calls.push({ at: time.elapsed(), input });
      if (input.beforeSequence !== undefined) {
        return makeRunLogs({
          entries: [makeLogEntry(1), makeLogEntry(2)],
          firstRetainedSequence: 1,
          lastSequence: 5,
          hasMoreBefore: false,
        });
      }
      if (input.afterSequence === undefined) {
        return makeRunLogs({
          entries: [makeLogEntry(3), makeLogEntry(4)],
          firstRetainedSequence: 1,
          lastSequence: 4,
          hasMoreBefore: true,
        });
      }
      if (input.afterSequence === 4) {
        return makeRunLogs({
          entries: [makeLogEntry(5)],
          firstRetainedSequence: 2,
          lastSequence: 5,
          hasMoreBefore: true,
        });
      }
      return makeRunLogs({
        entries: [makeLogEntry(6, { stream: 'stderr', text: 'exiting cleanly' })],
        firstRetainedSequence: 2,
        lastSequence: 6,
        hasMoreBefore: true,
      });
    },
    time,
  );

  const webview = new EventTarget() as Window;
  const document = Object.assign(new EventTarget(), { visibilityState: 'hidden', hasFocus: () => true }) as Document;
  const unbind = observeWindowAttention(monitor.setAttention, document, webview);

  // Hidden window makes zero calls even when watching an active run
  monitor.setTarget({ runId: baseRun.runId, active: true });
  time.step(8_000);
  expect(calls).toEqual([]);

  // Reveal focused -> immediate fetch + 1000ms cadence
  Object.assign(document, { visibilityState: 'visible' });
  document.dispatchEvent(new Event('visibilitychange'));
  time.step(0);
  await settle();
  expect(calls).toEqual([
    { at: 8_000, input: { runId: baseRun.runId, limit: 500 } },
  ]);
  expect(client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))?.entries.map((e) => e.sequence)).toEqual([3, 4]);

  // Load earlier via beforeSequence prepends entries 1, 2
  const loaded = await monitor.loadEarlier(300);
  expect(loaded).toBe(true);
  expect(calls[1]).toEqual({
    at: 8_000,
    input: { runId: baseRun.runId, beforeSequence: 3, limit: 300 },
  });
  expect(client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))?.entries.map((e) => e.sequence)).toEqual([1, 2, 3, 4]);
  expect(client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))?.hasMoreBefore).toBe(false);

  // Next focused tick at +1000ms uses afterSequence: 4 and evicts seq 1 due to firstRetainedSequence: 2
  time.step(999);
  expect(calls).toHaveLength(2);
  time.step(1);
  await settle();
  expect(calls[2]).toEqual({
    at: 9_000,
    input: { runId: baseRun.runId, afterSequence: 4, limit: 500 },
  });
  expect(client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))?.entries.map((e) => e.sequence)).toEqual([2, 3, 4, 5]);
  expect(client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))?.hasMoreBefore).toBe(false);

  // Blur slows cadence to 5000ms
  webview.dispatchEvent(new Event('blur'));
  time.step(4_999);
  expect(calls).toHaveLength(3);
  time.step(1);
  await settle();
  expect(calls).toHaveLength(4);
  expect(calls[3].at).toBe(14_000);

  // Focus + transition watched run to terminal -> performs exactly ONE immediate drain fetch, then stops polling
  webview.dispatchEvent(new Event('focus'));
  monitor.setTarget({ runId: baseRun.runId, active: false });
  await settle();
  expect(calls).toHaveLength(5);
  expect(calls[4].input).toEqual({ runId: baseRun.runId, afterSequence: 6, limit: 500 });
  expect(time.pending()).toBe(0);
  expect(client.getQueryData<ServiceRunLogsStatus>(serviceRunLogsStatusKey)?.active).toBe(false);

  time.step(30_000);
  await settle();
  expect(calls).toHaveLength(5);

  // Clearing target (switching to Details tab) leaves zero timers
  monitor.setTarget(null);
  expect(time.pending()).toBe(0);
  unbind();
  client.clear();
});

test('ServiceRunLogsMonitor immediately drains tail in-place when run exits while a log poll is in flight', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const calls: { at: number; input: GetServiceRunLogsInput }[] = [];
  let resolveInFlight!: (value: ServiceRunLogs) => void;

  const monitor = new ServiceRunLogsMonitor(
    client,
    (input) => {
      calls.push({ at: time.elapsed(), input });
      if (calls.length === 1) {
        return new Promise<ServiceRunLogs>((resolve) => {
          resolveInFlight = resolve;
        });
      }
      return Promise.resolve(
        makeRunLogs({
          entries: [makeLogEntry(3, { stream: 'stderr', text: 'final tail line' })],
          firstRetainedSequence: 1,
          lastSequence: 3,
        }),
      );
    },
    time,
  );

  monitor.setAttention('focused');
  monitor.setTarget({ runId: baseRun.runId, active: true });
  time.step(0);
  expect(calls).toEqual([{ at: 0, input: { runId: baseRun.runId, limit: 500 } }]);

  // Run exits while the first poll is still in flight
  monitor.setTarget({ runId: baseRun.runId, active: false });
  resolveInFlight(
    makeRunLogs({
      entries: [makeLogEntry(1), makeLogEntry(2)],
      firstRetainedSequence: 1,
      lastSequence: 2,
    }),
  );
  await settle();
  await settle();

  // Immediate in-place post-exit drain runs with 0ms clock advance and stops polling
  expect(calls).toEqual([
    { at: 0, input: { runId: baseRun.runId, limit: 500 } },
    { at: 0, input: { runId: baseRun.runId, afterSequence: 2, limit: 500 } },
  ]);
  expect(
    client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))?.entries.map((entry) => entry.sequence),
  ).toEqual([1, 2, 3]);
  expect(time.pending()).toBe(0);
  expect(client.getQueryData<ServiceRunLogsStatus>(serviceRunLogsStatusKey)?.active).toBe(false);

  time.step(10_000);
  await settle();
  expect(calls).toHaveLength(2);

  monitor.setTarget(null);
  client.clear();
});

test('bounded log cache enforces 2000 entries per run, 5 LRU runs, and purges on service delete & project removal', async () => {
  const client = new QueryClient();

  // Cap per-run entries to MAX_CLIENT_LOG_ENTRIES (2,000)
  const oversized = makeRunLogs({
    runId: 'r-oversized',
    entries: Array.from({ length: 2_250 }, (_, idx) => makeLogEntry(idx + 1)),
    firstRetainedSequence: 1,
    lastSequence: 2_250,
    hasMoreBefore: false,
  });
  const merged = mergeServiceRunLogs(undefined, oversized, 'tail');
  expect(merged.entries).toHaveLength(MAX_CLIENT_LOG_ENTRIES);
  expect(merged.entries[0].sequence).toBe(251);
  expect(merged.entries[merged.entries.length - 1].sequence).toBe(2_250);
  expect(merged.hasMoreBefore).toBe(true);

  // Enforce 5-run LRU cap across ['services', 'logs', runId]
  for (const id of ['r1', 'r2', 'r3', 'r4', 'r5']) {
    upsertServiceRunLogs(client, makeRunLogs({ serviceId: id === 'r5' ? 's2' : 's1', runId: id, entries: [makeLogEntry(1)] }));
  }
  // Touch r1 so r2 becomes the least-recently-used run
  upsertServiceRunLogs(client, makeRunLogs({ serviceId: 's1', runId: 'r1', entries: [makeLogEntry(2)], lastSequence: 2 }));
  upsertServiceRunLogs(client, makeRunLogs({ serviceId: 's2', runId: 'r6', entries: [makeLogEntry(1)] }));

  expect(client.getQueryData(serviceRunLogsKey('r2'))).toBeUndefined();
  expect(client.getQueryData(serviceRunLogsKey('r1'))).toBeDefined();
  expect(client.getQueryData(serviceRunLogsKey('r3'))).toBeDefined();
  expect(client.getQueryData(serviceRunLogsKey('r4'))).toBeDefined();
  expect(client.getQueryData(serviceRunLogsKey('r5'))).toBeDefined();
  expect(client.getQueryData(serviceRunLogsKey('r6'))).toBeDefined();

  // Purge s1 logs leaves s2 logs intact
  purgeServiceLogsForService(client, 's1');
  expect(client.getQueryData(serviceRunLogsKey('r1'))).toBeUndefined();
  expect(client.getQueryData(serviceRunLogsKey('r3'))).toBeUndefined();
  expect(client.getQueryData(serviceRunLogsKey('r4'))).toBeUndefined();
  expect(client.getQueryData(serviceRunLogsKey('r5'))).toBeDefined();
  expect(client.getQueryData(serviceRunLogsKey('r6'))).toBeDefined();

  // Project removal purges all ['services', 'logs'] entries
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  try {
    mockIPC((cmd) => {
      if (cmd === 'remove_project') return { outcome: 'removed' };
      if (cmd === 'list_projects') return { projects: [] };
      if (cmd === 'list_service_definitions') return { services: [] };
      throw new Error(`Unexpected command: ${cmd}`);
    });
    const observer = new MutationObserver(client, workspaceMutationOptions(client, () => {}));
    await observer.mutate({ kind: 'remove', projectId: 'p1' });
    expect(client.getQueryData(serviceRunLogsKey('r5'))).toBeUndefined();
    expect(client.getQueryData(serviceRunLogsKey('r6'))).toBeUndefined();
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});

test('Checkpoint 3d loopback health checks render truthful states across table, Details, and Logs without stale Healthy badges', () => {
  const endpoints = ready(inventory([socket]));
  const unconfiguredService: ServiceDefinition = {
    ...baseService,
    id: 's-no-health',
    healthUrl: null,
  };
  const runningUnconfigured: ServiceRun = {
    ...baseRun,
    serviceId: unconfiguredService.id,
    state: 'running',
    health: null,
  };

  // 1. Unconfigured healthUrl: running process + listening socket never invent HTTP health badges or rows
  expect(formatServiceHealthBadge(unconfiguredService, runningUnconfigured)).toBeNull();
  expect(describeServiceHealth(unconfiguredService, runningUnconfigured)).toBeNull();

  const unconfiguredMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [unconfiguredService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [runningUnconfigured] } }}
      initialMode={{ kind: 'service', serviceId: unconfiguredService.id }}
    />,
  );
  expect(unconfiguredMarkup).toContain('Running');
  expect(unconfiguredMarkup).toContain('<dt>Health URL</dt><dd class="selectable">Not configured</dd>');
  expect(unconfiguredMarkup).not.toContain('<dt>Health check</dt>');
  expect(unconfiguredMarkup).not.toContain('Healthy');
  expect(unconfiguredMarkup).not.toContain('Checking…');
  expect(unconfiguredMarkup).not.toContain('service-state-cell');

  // 2. Idle, stopping, exited, failed, or unknown runs with healthUrl clear live health badges and show Inactive
  const staleHealthyPayload: ServiceRunHealth = {
    status: 'healthy',
    checkedAt: '2026-11-25T02:00:02.000Z',
    lastHealthyAt: '2026-11-25T02:00:02.000Z',
    httpStatus: 200,
    latencyMs: 9,
    consecutiveFailures: 0,
    failureReason: null,
  };
  expect(formatServiceHealthBadge(baseService, undefined)).toBeNull();
  expect(describeServiceHealth(baseService, undefined)).toEqual({ kind: 'inactive' });

  for (const nonProbingState of ['stopping', 'exited', 'failed', 'unknown'] as const) {
    const nonProbingRun: ServiceRun = {
      ...baseRun,
      state: nonProbingState,
      exitCode: nonProbingState === 'exited' ? 0 : nonProbingState === 'failed' ? 1 : null,
      endedAt: nonProbingState === 'stopping' ? null : '2026-11-25T02:01:00.000Z',
      health: staleHealthyPayload,
    };
    expect(formatServiceHealthBadge(baseService, nonProbingRun)).toBeNull();
    expect(describeServiceHealth(baseService, nonProbingRun)).toEqual({ kind: 'inactive' });

    const inactiveMarkup = renderToStaticMarkup(
      <ServicesScreen
        endpoints={endpoints}
        owners={emptyFeed}
        refresh={async () => {}}
        services={{ data: [baseService] }}
        runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [nonProbingRun] } }}
        initialMode={{ kind: 'service', serviceId: 's1' }}
      />,
    );
    expect(inactiveMarkup).toContain('<dt>Health check</dt><dd class="muted">Inactive (probed while service is running)</dd>');
    expect(inactiveMarkup).not.toContain('>Healthy<');
    expect(inactiveMarkup).not.toContain('HTTP 200');
  }

  // 3. Active starting/running run awaiting first probe -> Checking…
  const checkingRun: ServiceRun = {
    ...baseRun,
    state: 'starting',
    health: {
      status: 'checking',
      checkedAt: null,
      lastHealthyAt: null,
      httpStatus: null,
      latencyMs: null,
      consecutiveFailures: 0,
      failureReason: null,
    },
  };
  expect(formatServiceHealthBadge(baseService, checkingRun)).toEqual({ label: 'Checking…', tone: 'neutral' });
  const checkingMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [checkingRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(checkingMarkup).toContain('service-state-cell');
  expect(checkingMarkup).toContain('Starting…');
  expect(checkingMarkup).toContain('Checking… · awaiting first response');
  expect(checkingMarkup).not.toContain('aria-label="Health check status"');

  // 4. Healthy (2xx) on both Details tab and pinned Logs tab header
  const healthyRun: ServiceRun = {
    ...baseRun,
    state: 'running',
    health: {
      status: 'healthy',
      checkedAt: '2026-11-25T02:00:02.000Z',
      lastHealthyAt: '2026-11-25T02:00:02.000Z',
      httpStatus: 200,
      latencyMs: 14,
      consecutiveFailures: 0,
      failureReason: null,
    },
  };
  expect(formatServiceHealthBadge(baseService, healthyRun)).toEqual({ label: 'Healthy', tone: 'success' });

  const healthyDetailsMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [healthyRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(healthyDetailsMarkup).toContain('data-tone="success"');
  expect(healthyDetailsMarkup).toContain('>Healthy<');
  expect(healthyDetailsMarkup).toContain('Healthy · HTTP 200 · 14 ms · Last checked ');
  expect(healthyDetailsMarkup).toContain('2026-11-25 02:00:02 UTC');
  expect(healthyDetailsMarkup).not.toContain('aria-label="Health check status"');

  const healthyLogsTabMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [healthyRun] } }}
      logs={{ snapshotsByRunId: { [healthyRun.runId]: makeRunLogs({ entries: [makeLogEntry(1)] }) } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs' }}
    />,
  );
  expect(healthyLogsTabMarkup).toContain('role="log"');
  expect(healthyLogsTabMarkup).toContain('>Healthy<');

  // 5. Booting Unreachable (connectionRefused / timedOut before first healthy response -> warning, not Degraded)
  const bootingRefusedRun: ServiceRun = {
    ...baseRun,
    health: {
      status: 'unhealthy',
      checkedAt: '2026-11-25T02:00:01.000Z',
      lastHealthyAt: null,
      httpStatus: null,
      latencyMs: 2,
      consecutiveFailures: 2,
      failureReason: 'connectionRefused',
    },
  };
  expect(formatServiceHealthBadge(baseService, bootingRefusedRun)).toEqual({ label: 'Unreachable', tone: 'warning' });
  expect(
    formatServiceHealthBadge(baseService, {
      ...bootingRefusedRun,
      health: { ...bootingRefusedRun.health!, failureReason: 'timedOut' },
    }),
  ).toEqual({ label: 'Unreachable', tone: 'warning' });

  const bootingMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [bootingRefusedRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(bootingMarkup).toContain('>Unreachable<');
  expect(bootingMarkup).toContain('data-tone="warning" aria-label="Health check status"');
  expect(bootingMarkup).toContain('Loopback endpoint unreachable');
  expect(bootingMarkup).toContain('Connection refused · 2 failures · Last checked ');
  expect(bootingMarkup).not.toContain('Degraded');

  // 6. Regressed Unhealthy (HTTP 503 & connectionRefused after prior 2xx -> danger + Degraded · Last healthy + bidi-safe URL)
  const bidiHealthService: ServiceDefinition = {
    ...baseService,
    healthUrl: 'https://localhost:8443/health\u202e',
  };
  const degradedHttpRun: ServiceRun = {
    ...baseRun,
    health: {
      status: 'unhealthy',
      checkedAt: '2026-11-25T02:05:10.000Z',
      lastHealthyAt: '2026-11-25T02:04:50.000Z',
      httpStatus: 503,
      latencyMs: 28,
      consecutiveFailures: 3,
      failureReason: 'httpStatus',
    },
  };
  expect(formatServiceHealthBadge(bidiHealthService, degradedHttpRun)).toEqual({ label: 'Unhealthy', tone: 'danger' });
  expect(
    formatServiceHealthBadge(baseService, {
      ...degradedHttpRun,
      health: { ...degradedHttpRun.health!, httpStatus: null, failureReason: 'connectionRefused' },
    }),
  ).toEqual({ label: 'Unhealthy', tone: 'danger' });

  const degradedMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [bidiHealthService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [degradedHttpRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(degradedMarkup).toContain('>Unhealthy<');
  expect(degradedMarkup).toContain('data-tone="danger" aria-label="Health check status"');
  expect(degradedMarkup).toContain('Unhealthy HTTP status (503)');
  expect(degradedMarkup).toContain('https://localhost:8443/health\\u{202e}');
  expect(degradedMarkup).toContain('Consecutive failures: 3');
  expect(degradedMarkup).toContain('Degraded · Last healthy ');
  expect(degradedMarkup).toContain('2026-11-25 02:04:50 UTC');
  expect(degradedMarkup).toContain('HTTP 503 · 3 failures · Last checked ');

  // 7. Redirect blocked (HTTP 302 -> warning, never followed)
  const redirectRun: ServiceRun = {
    ...baseRun,
    health: {
      status: 'unhealthy',
      checkedAt: '2026-11-25T02:06:00.000Z',
      lastHealthyAt: null,
      httpStatus: 302,
      latencyMs: 5,
      consecutiveFailures: 1,
      failureReason: 'redirectBlocked',
    },
  };
  expect(formatServiceHealthBadge(baseService, redirectRun)).toEqual({ label: 'Redirect blocked', tone: 'warning' });
  const redirectMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [redirectRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(redirectMarkup).toContain('>Redirect blocked<');
  expect(redirectMarkup).toContain('Redirect blocked (HTTP 302)');
  expect(redirectMarkup).toContain('DevOS never follows health-check redirects');
  expect(redirectMarkup).toContain('Redirect blocked (HTTP 302) · 1 failure · Last checked ');

  // 8. TLS & malformed/connection failure variants render clear, specific diagnostics
  const failureExpectations = [
    ['tlsUntrusted', 'TLS certificate untrusted', 'verified TLS certificates'],
    ['tlsUnavailable', 'System TLS backend unavailable', 'glib-networking'],
    ['tlsError', 'TLS handshake failed', 'verified TLS connection'],
    ['invalidHttpResponse', 'Invalid HTTP health response', 'HTTP/1.x status response'],
    ['connectionFailed', 'Loopback health check failed', 'Could not complete the loopback health request'],
  ] as const;
  for (const [reason, expectedTitle, expectedDetail] of failureExpectations) {
    const failureRun: ServiceRun = {
      ...baseRun,
      health: {
        status: 'unhealthy',
        checkedAt: '2026-11-25T02:07:00.000Z',
        lastHealthyAt: null,
        httpStatus: null,
        latencyMs: null,
        consecutiveFailures: 1,
        failureReason: reason,
      },
    };
    expect(formatServiceHealthBadge(baseService, failureRun)).toEqual({ label: 'Unhealthy', tone: 'danger' });
    const failureMarkup = renderToStaticMarkup(
      <ServicesScreen
        endpoints={endpoints}
        owners={emptyFeed}
        refresh={async () => {}}
        services={{ data: [baseService] }}
        runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [failureRun] } }}
        initialMode={{ kind: 'service', serviceId: 's1' }}
      />,
    );
    expect(failureMarkup).toContain(expectedTitle);
    expect(failureMarkup).toContain(expectedDetail);
  }
});

test('mergeServiceRunLogs never latches hasMoreBefore on incremental afterSequence tail polls when firstRetainedSequence is already in cache', () => {
  const endpoints = ready(inventory([]));
  const firstPoll = mergeServiceRunLogs(
    undefined,
    makeRunLogs({
      entries: [makeLogEntry(1)],
      firstRetainedSequence: 1,
      lastSequence: 1,
      hasMoreBefore: false,
    }),
    'tail',
  );
  expect(firstPoll.hasMoreBefore).toBe(false);

  // Server incremental slice [seq 2] has slice[0].sequence (2) > firstRetainedSequence (1), so incoming.hasMoreBefore is true
  const afterSecondLine = mergeServiceRunLogs(
    firstPoll,
    makeRunLogs({
      entries: [makeLogEntry(2)],
      firstRetainedSequence: 1,
      lastSequence: 2,
      hasMoreBefore: true,
    }),
    'tail',
  );
  expect(afterSecondLine.entries.map((e) => e.sequence)).toEqual([1, 2]);
  expect(afterSecondLine.hasMoreBefore).toBe(false);

  // Idle incremental poll with empty slice also keeps hasMoreBefore false while seq 1 is present
  const afterIdleTick = mergeServiceRunLogs(
    afterSecondLine,
    makeRunLogs({
      entries: [],
      firstRetainedSequence: 1,
      lastSequence: 2,
      hasMoreBefore: true,
    }),
    'tail',
  );
  expect(afterIdleTick.entries.map((e) => e.sequence)).toEqual([1, 2]);
  expect(afterIdleTick.hasMoreBefore).toBe(false);

  const markup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      logs={{ snapshotsByRunId: { [baseRun.runId]: afterIdleTick } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs' }}
    />,
  );
  expect(markup).not.toContain('Earlier retained lines exist in the 1 MiB run buffer');
  expect(markup).not.toContain('Load earlier');
});

test('loadEarlier clamps request limit to remaining 2000-entry capacity without creating missing-sequence tail holes', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const calls: GetServiceRunLogsInput[] = [];

  const cached1850 = makeRunLogs({
    entries: Array.from({ length: 1_850 }, (_, idx) => makeLogEntry(651 + idx)),
    firstRetainedSequence: 1,
    lastSequence: 2_500,
    hasMoreBefore: true,
  });
  upsertServiceRunLogs(client, cached1850, 'tail');

  const monitor = new ServiceRunLogsMonitor(
    client,
    async (input) => {
      calls.push(input);
      if (input.beforeSequence != null) {
        const count = input.limit ?? 300;
        const startSeq = input.beforeSequence - count;
        return makeRunLogs({
          entries: Array.from({ length: count }, (_, idx) => makeLogEntry(startSeq + idx)),
          firstRetainedSequence: 1,
          lastSequence: 2_500,
          hasMoreBefore: startSeq > 1,
        });
      }
      return makeRunLogs({
        entries: [makeLogEntry(2_501)],
        firstRetainedSequence: 1,
        lastSequence: 2_501,
        hasMoreBefore: true,
      });
    },
    time,
  );

  monitor.setTarget({ runId: baseRun.runId, active: true });
  const loaded = await monitor.loadEarlier(300);
  expect(loaded).toBe(true);
  expect(calls).toEqual([{ runId: baseRun.runId, beforeSequence: 651, limit: 150 }]);

  const afterLoad = client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))!;
  expect(afterLoad.entries).toHaveLength(MAX_CLIENT_LOG_ENTRIES);
  expect(afterLoad.entries[0].sequence).toBe(501);
  expect(afterLoad.entries[afterLoad.entries.length - 1].sequence).toBe(2_500);
  expect(afterLoad.lastSequence).toBe(2_500);
  expect(afterLoad.hasMoreBefore).toBe(true);
  for (let i = 0; i < afterLoad.entries.length; i++) {
    expect(afterLoad.entries[i].sequence).toBe(501 + i);
  }

  // At 2,000 entries, loadEarlier returns false immediately without issuing IPC
  expect(await monitor.loadEarlier(300)).toBe(false);
  expect(calls).toHaveLength(1);

  // Direct mergeServiceRunLogs('before') across 2,000 cap also preserves tail up to lastSequence
  const directMerged = mergeServiceRunLogs(
    cached1850,
    makeRunLogs({
      entries: Array.from({ length: 300 }, (_, idx) => makeLogEntry(351 + idx)),
      firstRetainedSequence: 1,
      lastSequence: 2_500,
      hasMoreBefore: true,
    }),
    'before',
  );
  expect(directMerged.entries).toHaveLength(MAX_CLIENT_LOG_ENTRIES);
  expect(directMerged.entries[0].sequence).toBe(501);
  expect(directMerged.entries[directMerged.entries.length - 1].sequence).toBe(2_500);
  expect(directMerged.lastSequence).toBe(2_500);

  monitor.setTarget(null);
  client.clear();
});

test('ServiceRunLogsMonitor preserves paused history at 2000-entry capacity, tracks unreadBelow, and re-syncs fresh tail on resume', async () => {
  const time = fakeClock();
  const client = new QueryClient();
  const calls: GetServiceRunLogsInput[] = [];
  let resolveMidFlight!: (value: ServiceRunLogs) => void;

  const monitor = new ServiceRunLogsMonitor(
    client,
    (input) => {
      calls.push(input);
      if (input.afterSequence === undefined) {
        if (calls.length === 1) {
          return Promise.resolve(
            makeRunLogs({
              entries: Array.from({ length: 1_900 }, (_, idx) => makeLogEntry(idx + 1)),
              firstRetainedSequence: 1,
              lastSequence: 1_900,
            }),
          );
        }
        return Promise.resolve(
          makeRunLogs({
            entries: Array.from({ length: 500 }, (_, idx) => makeLogEntry(1_951 + idx)),
            firstRetainedSequence: 1,
            lastSequence: 2_450,
            hasMoreBefore: true,
          }),
        );
      }
      if (input.afterSequence === 1_900) {
        return Promise.resolve(
          makeRunLogs({
            entries: Array.from({ length: 250 }, (_, idx) => makeLogEntry(1_901 + idx)),
            firstRetainedSequence: 1,
            lastSequence: 2_150,
            hasMoreBefore: true,
          }),
        );
      }
      if (input.afterSequence === 2_150) {
        return new Promise<ServiceRunLogs>((resolve) => {
          resolveMidFlight = resolve;
        });
      }
      return Promise.resolve(
        makeRunLogs({
          entries: [makeLogEntry(2_451)],
          firstRetainedSequence: 1,
          lastSequence: 2_451,
          hasMoreBefore: true,
        }),
      );
    },
    time,
  );

  monitor.setAttention('focused');
  monitor.setTarget({ runId: baseRun.runId, active: true });
  time.step(0);
  await settle();

  // Pause follow at sequence 1,900
  monitor.setTarget({ runId: baseRun.runId, active: true, paused: true });

  // First paused tick emits 1901..=2150 -> fills cache to 1..=2000 without evicting line 1, advances lastSequence to 2150
  time.step(1_000);
  await settle();
  const pausedAtCap = client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))!;
  expect(pausedAtCap.entries).toHaveLength(MAX_CLIENT_LOG_ENTRIES);
  expect(pausedAtCap.entries[0].sequence).toBe(1);
  expect(pausedAtCap.entries[pausedAtCap.entries.length - 1].sequence).toBe(2_000);
  expect(pausedAtCap.lastSequence).toBe(2_150);
  expect(hasSkippedTailEntries(pausedAtCap)).toBe(true);

  const windowWhilePaused = sliceRenderedLogWindow(pausedAtCap.entries, {
    renderLimit: 300,
    follow: false,
    pausedEndSeq: 1_900,
    seenSeq: 1_900,
    latestAvailableSequence: 2_000,
    latestServerSequence: pausedAtCap.lastSequence,
    maxCachedSequence: 2_000,
  });
  expect(windowWhilePaused.shown[0].sequence).toBe(1_601);
  expect(windowWhilePaused.shown[windowWhilePaused.shown.length - 1].sequence).toBe(1_900);
  expect(windowWhilePaused.unreadBelow).toBe(250);

  // Start second paused tick (afterSequence: 2150) and resume Follow mid-flight -> must immediately resync fresh tail without hole
  time.step(1_000);
  expect(calls[2]).toEqual({ runId: baseRun.runId, afterSequence: 2_150, limit: 500 });
  monitor.setTarget({ runId: baseRun.runId, active: true, paused: false });

  resolveMidFlight(
    makeRunLogs({
      entries: Array.from({ length: 300 }, (_, idx) => makeLogEntry(2_151 + idx)),
      firstRetainedSequence: 1,
      lastSequence: 2_450,
      hasMoreBefore: true,
    }),
  );
  await settle();
  await settle();

  expect(calls[3]).toEqual({ runId: baseRun.runId, limit: 500 });
  const resynced = client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))!;
  expect(hasSkippedTailEntries(resynced)).toBe(false);
  expect(resynced.entries[0].sequence).toBe(1_951);
  expect(resynced.entries[resynced.entries.length - 1].sequence).toBe(2_450);
  expect(resynced.lastSequence).toBe(2_450);
  expect(resynced.hasMoreBefore).toBe(true);

  // Subsequent tick resumes incremental afterSequence: 2450
  time.step(1_000);
  await settle();
  expect(calls[4]).toEqual({ runId: baseRun.runId, afterSequence: 2_450, limit: 500 });
  expect(
    client.getQueryData<ServiceRunLogs>(serviceRunLogsKey(baseRun.runId))?.entries[500]?.sequence,
  ).toBe(2_451);

  monitor.setTarget(null);
  monitor.setAttention('hidden');
  client.clear();
});

test('ServiceInspector Clear view watermark, Show all retained, and stdout/stderr stream filtering render accurately', () => {
  const endpoints = ready(inventory([]));
  const mixedSnapshot = makeRunLogs({
    entries: [
      makeLogEntry(1, { stream: 'stdout', text: 'booting server' }),
      makeLogEntry(2, { stream: 'stderr', text: 'warn: deprecated flag' }),
      makeLogEntry(3, { stream: 'stdout', text: 'listening on 5173' }),
      makeLogEntry(4, { stream: 'stderr', text: 'error: request failed' }),
      makeLogEntry(5, { stream: 'stdout', text: 'recovered' }),
    ],
    firstRetainedSequence: 1,
    lastSequence: 5,
  });

  // Stream filter: stderr only
  const stderrMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      logs={{ snapshotsByRunId: { [baseRun.runId]: mixedSnapshot } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs', streamFilter: 'stderr' }}
    />,
  );
  expect(stderrMarkup).toContain('warn: deprecated flag');
  expect(stderrMarkup).toContain('error: request failed');
  expect(stderrMarkup).not.toContain('booting server');
  expect(stderrMarkup).not.toContain('listening on 5173');

  // Stream filter with zero matching stderr lines renders empty-stream state + Show all streams
  const stdoutOnlySnapshot = makeRunLogs({
    entries: [makeLogEntry(1, { stream: 'stdout', text: 'stdout only' })],
    firstRetainedSequence: 1,
    lastSequence: 1,
  });
  const emptyStderrMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      logs={{ snapshotsByRunId: { [baseRun.runId]: stdoutOnlySnapshot } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs', streamFilter: 'stderr' }}
    />,
  );
  expect(emptyStderrMarkup).toContain('No stderr lines in the retained buffer.');
  expect(emptyStderrMarkup).toContain('Show all streams');

  // Clear view watermark hides lines <= clearedThrough while keeping newer lines and Show all retained
  const partiallyClearedMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      logs={{
        snapshotsByRunId: {
          [baseRun.runId]: { ...mixedSnapshot, firstRetainedSequence: 1, hasMoreBefore: true },
        },
      }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs', clearedThrough: 3 }}
    />,
  );
  expect(partiallyClearedMarkup).toContain('Cleared 3 earlier lines from view.');
  expect(partiallyClearedMarkup).toContain('Show all retained');
  expect(partiallyClearedMarkup).not.toContain('booting server');
  expect(partiallyClearedMarkup).not.toContain('listening on 5173');
  expect(partiallyClearedMarkup).toContain('error: request failed');
  expect(partiallyClearedMarkup).toContain('recovered');
  expect(partiallyClearedMarkup).not.toContain('Load earlier');

  // Clearing all retained lines renders explicit Clear view empty notice
  const fullyClearedMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
      logs={{ snapshotsByRunId: { [baseRun.runId]: mixedSnapshot } }}
      initialMode={{ kind: 'service', serviceId: 's1', tab: 'logs', clearedThrough: 5 }}
    />,
  );
  expect(fullyClearedMarkup).toContain('All 5 retained lines hidden by Clear view.');
  expect(fullyClearedMarkup).toContain('Show all retained');
});

test('Services workbench wraps ToolbarSlot for Escape dismissal, upserts definitions into cache, and delegates LogViewer scroll below 860x520', () => {
  const endpoints = ready(inventory([]));

  // ToolbarSlot renders inside <section class="services-workbench"> so Escape on Add service closes inspector
  const createMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      projectChoices={[fixtureProject]}
      initialMode={{ kind: 'create', projectId: 'p1' }}
    />,
  );
  const workbenchStart = createMarkup.indexOf('<section class="services-workbench"');
  const toolbarPos = createMarkup.indexOf('Add service');
  const formHeadingPos = createMarkup.indexOf('<h2 tabindex="-1">Add service definition</h2>');
  expect(workbenchStart).toBeGreaterThanOrEqual(0);
  expect(toolbarPos).toBeGreaterThan(workbenchStart);
  expect(formHeadingPos).toBeGreaterThan(toolbarPos);

  const editMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      projectChoices={[fixtureProject]}
      initialMode={{ kind: 'edit', serviceId: 's1' }}
    />,
  );
  expect(editMarkup).toContain('<h2 tabindex="-1">Edit service definition</h2>');

  // upsertServiceDefinition updates existing entries in place and appends new definitions immediately
  const client = new QueryClient();
  const secondService: ServiceDefinition = { ...baseService, id: 's2', name: 'API' };
  upsertServiceDefinition(client, baseService);
  upsertServiceDefinition(client, secondService);
  expect(
    client.getQueryData<{ services: ServiceDefinition[] }>(serviceDefinitionsQuery.queryKey)?.services.map((s) => s.id),
  ).toEqual(['s1', 's2']);

  const renamedFirst: ServiceDefinition = { ...baseService, name: 'Web UI' };
  upsertServiceDefinition(client, renamedFirst);
  expect(
    client.getQueryData<{ services: ServiceDefinition[] }>(serviceDefinitionsQuery.queryKey)?.services.map((s) => [s.id, s.name]),
  ).toEqual([
    ['s1', 'Web UI'],
    ['s2', 'API'],
  ]);
  client.clear();

  // resolveLogScrollContainer selects viewport when overflowY !== 'visible' and .inspector-pane when overflowY === 'visible' (640x460)
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  let mockOverflowY = 'auto';
  Object.defineProperty(globalThis, 'window', {
    configurable: true,
    value: {
      getComputedStyle: () => ({ overflowY: mockOverflowY }),
    },
  });
  try {
    const inspectorPane = { scrollHeight: 900, clientHeight: 460 } as unknown as HTMLElement;
    const viewport = {
      scrollHeight: 600,
      clientHeight: 300,
      closest: (selector: string) => (selector === '.inspector-pane' ? inspectorPane : null),
    } as unknown as HTMLElement;

    expect(resolveLogScrollContainer(null)).toBeNull();
    expect(resolveLogScrollContainer(viewport)).toBe(viewport);

    mockOverflowY = 'visible';
    expect(resolveLogScrollContainer(viewport)).toBe(inspectorPane);
  } finally {
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('Windows CTRL_C, JOB_TERMINATE, and .exe runner signals render accurately while keeping Linux SIGTERM/SIGKILL copy intact', () => {
  expect(matchesTrackedScriptCommand('bun.exe', ['run', 'dev'], 'dev')).toBe(true);
  expect(matchesTrackedScriptCommand('C:\\Users\\dev\\.bun\\bin\\bun.exe', ['run', 'dev'], 'dev')).toBe(true);
  expect(matchesTrackedScriptCommand('C:\\Program Files\\nodejs\\pnpm.EXE', ['run', 'dev'], 'dev')).toBe(true);
  expect(matchesTrackedScriptCommand('cmd.exe', ['run', 'dev'], 'dev')).toBe(false);

  const winCtrlCRun: ServiceRun = {
    runId: '11111111-2222-4333-8444-555555555555',
    serviceId: 's1',
    state: 'exited',
    startedAt: stamp,
    endedAt: stamp,
    exitCode: null,
    signal: 'CTRL_C',
    outcomeReason: 'stopped',
    forceStopAvailable: false,
    stopRetryAvailable: false,
    escapedDescendantsWarning: false,
    health: null,
  };
  expect(formatRunStateBadge(winCtrlCRun)).toEqual({
    label: 'Stopped (CTRL_C)',
    tone: 'neutral',
  });

  const winJobTerminateRun: ServiceRun = {
    ...winCtrlCRun,
    state: 'failed',
    signal: 'JOB_TERMINATE',
    outcomeReason: 'force_stopped',
  };
  const winCleanupRun: ServiceRun = {
    ...winCtrlCRun,
    state: 'stopping',
    signal: null,
    outcomeReason: 'job_terminate_sent_cleanup_pending',
  };
  expect(formatForceStopFeedback({ outcome: 'signalSent', run: winCleanupRun })).toBe(
    'Job termination sent; waiting for process group cleanup.',
  );

  const service: ServiceDefinition = {
    id: 's1',
    projectId: 'p1',
    projectName: 'win-app',
    name: 'API',
    executable: 'bun',
    resolvedExecutable: 'C:\\Users\\dev\\.bun\\bin\\bun.exe',
    args: ['run', 'dev'],
    relativeCwd: '',
    verifiedCwd: 'C:\\Work\\win-app',
    healthUrl: null,
    manifestSource: 'package.json',
    manifestScriptName: 'dev',
    approvedScriptPreview: 'vite',
    approvalStatus: 'approved',
    approvedAt: stamp,
    createdAt: stamp,
    updatedAt: stamp,
    scriptDrift: null,
    envPreview: { passedNames: ['PATH'], filteredCount: 1 },
  };

  const ctrlCMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={emptyFeed}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [service] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [winCtrlCRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(ctrlCMarkup).toContain('Stopped (CTRL_C)');
  expect(ctrlCMarkup).toContain('Stopped gracefully after CTRL_C.');

  const jobTermMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={emptyFeed}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [service] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [winJobTerminateRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(jobTermMarkup).toContain('Force-stopped via Job Object termination.');

  const cleanupMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={emptyFeed}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [service] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [winCleanupRun] } }}
      initialMode={{ kind: 'service', serviceId: 's1' }}
    />,
  );
  expect(cleanupMarkup).toContain('Job Object termination was sent to the process group.');
});

test('ServicesScreen surface tabs switch cleanly and leave inspector closed by default', () => {
  const endpoints = ready(inventory([socket]));
  const ownedDefault = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
    />,
  );
  expect(ownedDefault).toContain('role="tab" class="view-tab" aria-selected="true" tabindex="0"><span>Owned services</span><span class="view-tab-count tabular">1</span>');
  expect(ownedDefault).toContain('role="tab" class="view-tab" aria-selected="false" tabindex="-1"><span>Listening ports</span><span class="view-tab-count tabular">1</span>');
  expect(ownedDefault).toContain('id="service-search"');
  expect(ownedDefault).not.toContain('id="port-search"');
  expect(ownedDefault).not.toContain('<aside class="inspector-pane"');

  const portsExplicit = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      initialSurface="ports"
    />,
  );
  expect(portsExplicit).toContain('role="tab" class="view-tab" aria-selected="false" tabindex="-1"><span>Owned services</span>');
  expect(portsExplicit).toContain('role="tab" class="view-tab" aria-selected="true" tabindex="0"><span>Listening ports</span>');
  expect(portsExplicit).toContain('id="port-search"');
  expect(portsExplicit).not.toContain('id="service-search"');
  expect(portsExplicit).not.toContain('<aside class="inspector-pane"');

  const portsBySearch = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      search="8443"
    />,
  );
  expect(portsBySearch).toContain('id="port-search"');
  expect(portsBySearch).toContain('Port 8443');
});
