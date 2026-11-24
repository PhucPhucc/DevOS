import { expect, test } from 'bun:test';
import { QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { observeWindowAttention } from '../src/app/window-attention';
import {
  emptyFeed, listenerKey, ListenerMonitor, processKey, type Feed,
} from '../src/features/services/listener-monitor';
import { ServicesScreen } from '../src/features/services/services-page';
import {
  formatServiceMutationFeedback,
  hasTrackedSubdirectoryMismatch,
  isNameOnlyServiceEdit,
  matchesTrackedScriptCommand,
} from '../src/features/services/services-data';
import type { ListenerRow, ListenerSnapshot, ProcessSnapshot } from '../src/ipc/listeners';
import type { ServiceDefinition } from '../src/ipc/services';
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
  expect(approvedMarkup).toContain('/usr/bin/bun');
  expect(approvedMarkup).toContain('HOME, PATH');
  expect(approvedMarkup).toContain('2 passed · 3 filtered');
  expect(approvedMarkup).not.toContain('Running');
  expect(approvedMarkup).not.toContain('Start');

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
