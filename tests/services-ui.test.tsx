import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { MutationObserver, QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { observeWindowAttention } from '../src/app/window-attention';
import {
  emptyFeed, listenerKey, ListenerMonitor, processKey, type Feed,
} from '../src/features/services/listener-monitor';
import { ServicesScreen } from '../src/features/services/services-page';
import {
  formatForceStopFeedback,
  formatRunStateBadge,
  formatServiceMutationFeedback,
  hasTrackedSubdirectoryMismatch,
  isNameOnlyServiceEdit,
  matchesTrackedScriptCommand,
  serviceRunsKey,
  ServiceRunsMonitor,
  serviceRunsStatusKey,
  startServiceMutationOptions,
  upsertServiceRun,
  type ServiceRunsStatus,
} from '../src/features/services/services-data';
import type { ListenerRow, ListenerSnapshot, ProcessSnapshot } from '../src/ipc/listeners';
import type { ServiceDefinition, ServiceRun, ServiceRunList } from '../src/ipc/services';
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
  const render = (search = '') => renderToStaticMarkup(<ServicesScreen
    endpoints={endpoints} owners={owners} projects={new Map([['p1', 'My workspace']])}
    search={search} refresh={async () => {}} />);
  const markup = render();
  expect(markup).toContain('3 listening sockets');
  expect(markup).toContain('Project dev servers');
  expect(markup).toContain('My workspace');
  expect(markup).toContain('Reachable on the network');
  expect(markup).toContain('This computer only');
  expect(markup).toContain('Not inside a registered project');
  expect(markup).toContain('Socket UID unavailable');
  expect(markup).toContain('Technical details');
  expect(markup).toContain('Socket inode');
  expect(markup).toContain('<th scope="col">Reachability</th>');
  expect(markup).toContain('aria-current="true"><span class="tabular">Port 8443');
  expect(markup.match(/<aside class="inspector-pane"/g)).toHaveLength(1);
  expect(markup).not.toContain('service-port-details');
  expect(markup).not.toContain('old-port-process');
  expect(markup.match(/<details class="services-group">/g)).toHaveLength(2);
  expect(markup).toContain('docker-proxy');
  expect(markup).toContain('Flatpak');

  const matching = render('3000');
  expect(matching).toContain('<details class="services-group" open="">');
  expect(matching).toContain('1 matching socket');
  expect(matching).toContain('Port 3000');
  expect(matching).toContain('aria-current="true"><span class="tabular">Port 3000');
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

  const approvedMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [baseService] }} />,
  );
  expect(approvedMarkup).toContain('Owned services');
  expect(approvedMarkup).toContain('Approved');
  expect(approvedMarkup).toContain('Stopped');
  expect(approvedMarkup).toContain('aria-label="Start Frontend"');
  expect(approvedMarkup).toContain('/usr/bin/bun');
  expect(approvedMarkup).toContain('HOME, PATH');
  expect(approvedMarkup).toContain('2 passed · 3 filtered');
  expect(approvedMarkup).not.toContain('Running');

  const driftService: ServiceDefinition = {
    ...baseService,
    approvalStatus: 'scriptChanged',
    scriptDrift: { approvedScript: 'vite --port 5173', currentScript: 'vite --port 4000', previewIdentical: false },
  };
  const driftMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [driftService] }} />,
  );
  expect(driftMarkup).toContain('Script changed');
  expect(driftMarkup).toContain('vite --port 5173');
  expect(driftMarkup).toContain('vite --port 4000');
  expect(driftMarkup).toContain('package.json script string only');
  expect(driftMarkup).toContain('Review &amp; approve');

  const identicalPreviewDrift: ServiceDefinition = {
    ...baseService,
    approvalStatus: 'scriptChanged',
    scriptDrift: { approvedScript: 'echo long…', currentScript: 'echo long…', previewIdentical: true },
  };
  const identicalMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [identicalPreviewDrift] }} />,
  );
  expect(identicalMarkup).toContain('1,024-character preview matches');

  const mismatchService: ServiceDefinition = {
    ...baseService,
    relativeCwd: 'apps/sub',
    verifiedCwd: '/tmp/web-app/apps/sub',
    approvalStatus: 'needsReview',
  };
  const mismatchMarkup = renderToStaticMarkup(
    <ServicesScreen endpoints={endpoints} owners={emptyFeed} refresh={async () => {}}
      services={{ data: [mismatchService] }} />,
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
  escapedDescendantsWarning: false,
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

  const runningMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
      runs={{ data: { supervisorAvailable: true, supervisorIssue: null, runs: [baseRun] } }}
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
    signal: 9,
    outcomeReason: 'app_restarted',
    escapedDescendantsWarning: true,
  };
  const lockUnavailableMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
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
  expect(lockUnavailableMarkup).toContain('Signal 9');
  expect(lockUnavailableMarkup).toContain('DevOS restarted while this run was active');
  expect(lockUnavailableMarkup).toContain('aria-label="Start Frontend" disabled=""');

  const missingStatusMarkup = renderToStaticMarkup(
    <ServicesScreen
      endpoints={endpoints}
      owners={emptyFeed}
      refresh={async () => {}}
      services={{ data: [baseService] }}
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
