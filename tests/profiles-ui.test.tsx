import { expect, test } from 'bun:test';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import type { PollClock } from '../src/app/attention-poll';
import {
  normalizeProfileEdit,
  ProfileEditor,
  validUserServiceName,
} from '../src/features/profiles/profile-editor';
import {
  profileListKey,
  profilePreviewKey,
  profileRunKey,
  ProfileRunMonitor,
  ProfilesScreen,
  RunDetails,
  StepPreview,
} from '../src/features/profiles/profiles-page';
import type { Profile, ProfileList, ProfilePreview, ProfileRun } from '../src/ipc/profiles';
import type { IpcError } from '../src/ipc/settings';

const step = { id: 'step', position: 0, action: { kind: 'startUserUnit', unitName: 'demo.service' } } as const;

test('profile editor associates duplicate service names with different project paths and IDs', () => {
  const profile: Profile = {
    id: 'profile', name: 'Fixture', revision: 1, stepCount: 1, createdAt: '', updatedAt: '',
    steps: [{ id: 'owned', position: 0, action: { kind: 'startOwnedService', serviceId: 'api-internal' } }],
  };
  const html = renderToStaticMarkup(<QueryClientProvider client={new QueryClient()}>
    <ProfileEditor profile={profile} owned={[
      { id: 'api-client', label: 'API — /projects/client/workspace' },
      { id: 'api-internal', label: 'API — /projects/internal/workspace' },
    ]} access pending={false} onSave={() => {}} onCancel={() => {}} />
  </QueryClientProvider>);
  expect(html).toContain('<option value="api-client">API — /projects/client/workspace</option>');
  expect(html).toContain('<option value="api-internal" selected="">API — /projects/internal/workspace</option>');
});

test('profile preview renders blocked permission and labels stale data', () => {
  const preview: ProfilePreview = {
    profile: { id: 'profile', name: 'Fixture', revision: 2, stepCount: 1, createdAt: '', updatedAt: '', steps: [step] },
    sampledAt: '2026-11-30T10:00:00Z', previewToken: null,
    steps: [{ id: 'step', position: 0, target: 'demo.service', executable: null, cwd: null,
      argumentCount: null, state: 'blocked', code: 'PERMISSION_DENIED' }],
  };
  const html = renderToStaticMarkup(<StepPreview preview={preview} owned={[]} stale />);
  expect(html).toContain('Stale preview');
  expect(html).toContain('Permission to access the target was denied.');
  expect(html).toContain('demo.service');
});

test('run inspector separates earlier success, unconfirmed job, and skipped later steps', () => {
  const run: ProfileRun = {
    runId: 'run', profileId: 'profile', state: 'unconfirmed', profileName: 'Fixture',
    revision: 2, startedAt: '2026-11-30T10:00:00Z', endedAt: null, cancelRequestedAt: null,
    steps: [
      { ...step, target: 'demo.service', state: 'succeeded', reason: null, queued: null,
        startedAt: null, endedAt: null, serviceRunId: null },
      { ...step, id: 'next', position: 1, target: 'next.service', state: 'unconfirmed', reason: 'jobUnconfirmed',
        queued: 'yes', startedAt: null, endedAt: null, serviceRunId: null },
      { ...step, id: 'later', position: 2, target: 'later.service', state: 'skipped', reason: 'priorStepUnconfirmed',
        queued: null, startedAt: null, endedAt: null, serviceRunId: null },
    ],
  };
  const html = renderToStaticMarkup(<RunDetails run={run} stale={false} />);
  expect(html).toContain('Succeeded');
  expect(html).toContain('systemd accepted the job.');
  expect(html).toContain('Skipped');
  expect(html).toContain('Earlier changes may still be in effect.');
});

test('ProfileEditor validates user service names, trims unitName, and catches trimmed duplicates', () => {
  expect(validUserServiceName('demo.service')).toBe(true);
  expect(validUserServiceName('  demo@1.service  ')).toBe(true);
  expect(validUserServiceName('demo')).toBe(false);
  expect(validUserServiceName('demo@.service')).toBe(false);
  expect(validUserServiceName('demo@1@2.service')).toBe(false);
  expect(validUserServiceName('.service')).toBe(false);
  expect(
    normalizeProfileEdit('  Morning  ', [
      { kind: 'startUserUnit', unitName: '  demo.service  ' },
      { kind: 'startOwnedService', serviceId: 'svc-1' },
    ]),
  ).toEqual({
    name: 'Morning',
    steps: [
      { kind: 'startUserUnit', unitName: 'demo.service' },
      { kind: 'startOwnedService', serviceId: 'svc-1' },
    ],
  });

  const invalidHtml = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <ProfileEditor
        profile={{
          id: 'p1', name: 'Bad', revision: 1, stepCount: 1, createdAt: '', updatedAt: '',
          steps: [{ id: 's1', position: 0, action: { kind: 'startUserUnit', unitName: 'demo@.service' } }],
        }}
        owned={[]}
        access
        pending={false}
        onSave={() => {}}
        onCancel={() => {}}
      />
    </QueryClientProvider>,
  );
  expect(invalidHtml).toContain('role="alert"');
  expect(invalidHtml).toContain('Enter an exact user service name ending in .service');
  expect(invalidHtml).toContain('type="submit" disabled=""');

  const duplicateHtml = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <ProfileEditor
        profile={{
          id: 'p2', name: 'Dup', revision: 1, stepCount: 2, createdAt: '', updatedAt: '',
          steps: [
            { id: 's1', position: 0, action: { kind: 'startUserUnit', unitName: 'demo.service' } },
            { id: 's2', position: 1, action: { kind: 'stopUserUnit', unitName: ' demo.service ' } },
          ],
        }}
        owned={[]}
        access
        pending={false}
        onSave={() => {}}
        onCancel={() => {}}
      />
    </QueryClientProvider>,
  );
  expect(duplicateHtml).toContain('Each target can appear only once in this profile.');
  expect(duplicateHtml).toContain('type="submit" disabled=""');
});

test('ProfileRunMonitor polls at 1s focused / 5s unfocused, stops permanently when terminal, and performs single-shot terminal inspect', async () => {
  const client = new QueryClient();
  let elapsed = 0;
  const queue = new Map<() => void, number>();
  const clock: PollClock = {
    elapsed: () => elapsed,
    schedule(run, delay) {
      queue.set(run, elapsed + delay);
      return () => queue.delete(run);
    },
  };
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

  client.setQueryData<ProfileList>(profileListKey, {
    profiles: [],
    ownedServices: [],
    latestRun: { runId: 'r1', profileId: 'p1', state: 'running' },
  });

  const baseRun: ProfileRun = {
    runId: 'r1',
    profileId: 'p1',
    state: 'running',
    profileName: 'Morning',
    revision: 1,
    startedAt: '2026-11-30T10:00:00Z',
    endedAt: null,
    cancelRequestedAt: null,
    steps: [{ ...step, target: 'demo.service', state: 'running', startedAt: '2026-11-30T10:00:00Z', endedAt: null, reason: null, serviceRunId: null, queued: null }],
  };

  let calls = 0;
  const responses: ProfileRun[] = [
    baseRun,
    baseRun,
    { ...baseRun, state: 'succeeded', endedAt: '2026-11-30T10:00:06Z' },
  ];
  const monitor = new ProfileRunMonitor(
    client,
    'r1',
    async () => responses[Math.min(calls++, responses.length - 1)],
    undefined,
    clock,
  );

  monitor.sync('focused', true, false);
  await advance(0);
  expect(calls).toBe(1);
  expect([...queue.values()]).toEqual([1_000]);

  monitor.sync('unfocused', true, false);
  expect([...queue.values()]).toEqual([5_000]);

  monitor.sync('hidden', true, false);
  expect(queue.size).toBe(0);

  monitor.sync('focused', true, false);
  await advance(5_000);
  expect(calls).toBe(2);
  expect([...queue.values()]).toEqual([6_000]);

  await advance(6_000);
  expect(calls).toBe(3);
  expect(queue.size).toBe(0);
  expect(client.getQueryData<ProfileList>(profileListKey)?.latestRun?.state).toBe('succeeded');

  // Focus/blur transitions after completion must not re-enable polling.
  monitor.sync('unfocused', false, true);
  monitor.sync('focused', false, true);
  await advance(15_000);
  expect(calls).toBe(3);
  expect(queue.size).toBe(0);
  monitor.dispose();

  // An already-finished run skips background polling until inspected, then fetches once.
  let terminalCalls = 0;
  const terminalMonitor = new ProfileRunMonitor(
    client,
    'r2',
    async () => {
      terminalCalls++;
      return { ...baseRun, runId: 'r2', state: 'failed' };
    },
    undefined,
    clock,
  );
  terminalMonitor.sync('focused', false, false);
  await advance(20_000);
  expect(terminalCalls).toBe(0);

  terminalMonitor.sync('focused', false, true);
  await advance(20_000);
  expect(terminalCalls).toBe(1);
  expect(queue.size).toBe(0);

  terminalMonitor.sync('unfocused', false, true);
  await advance(30_000);
  expect(terminalCalls).toBe(1);
  terminalMonitor.dispose();
  client.clear();
});

test('ProfilesScreen renders Retry preview and keeps Delete enabled on preview error', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retryOnMount: false } } });
  client.setQueryData<ProfileList>(profileListKey, {
    profiles: [{
      id: 'p1',
      name: 'Morning',
      revision: 3,
      stepCount: 1,
      createdAt: '2026-11-30T10:00:00Z',
      updatedAt: '2026-11-30T10:00:00Z',
    }],
    ownedServices: [],
    latestRun: null,
  });
  const previewFailure: IpcError = {
    code: 'TIMEOUT',
    message: 'Preview timed out.',
    retryable: true,
  };
  await expect(
    client.fetchQuery({
      queryKey: profilePreviewKey('p1'),
      queryFn: () => Promise.reject(previewFailure),
      retry: false,
    }),
  ).rejects.toEqual(previewFailure);

  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <ProfilesScreen attention="focused" initialPanel={{ kind: 'profile', id: 'p1' }} />
    </QueryClientProvider>,
  );
  expect(html).toContain('Preview timed out.');
  expect(html).toContain('<button class="button secondary-button" type="button">Retry preview</button>');
  expect(html).toContain('<button class="button secondary-button profile-delete-button" type="button">Delete</button>');
  expect(html).toContain('disabled="">Run profile</button>');
  expect(html).toContain('disabled="">Edit</button>');
  expect(client.getQueryData(profileRunKey('missing'))).toBeUndefined();
  client.clear();
});

test('Windows mode (userUnitsSupported: false) hides systemd actions, guards portable steps without calling listUnits, and adjusts preview and run copy', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const { clearMocks, mockIPC } = await import('@tauri-apps/api/mocks');
  const invoked: string[] = [];

  try {
    mockIPC((cmd) => {
      invoked.push(cmd);
      throw new Error(`Unexpected IPC invocation: ${cmd}`);
    });

    // 1. New / owned-service step shows only Start DevOS service in Action <select>.
    const ownedProfile: Profile = {
      id: 'p-win',
      name: 'Windows Dev',
      revision: 1,
      stepCount: 1,
      createdAt: '',
      updatedAt: '',
      steps: [{ id: 's1', position: 0, action: { kind: 'startOwnedService', serviceId: 'svc-1' } }],
    };
    const ownedEditorHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <ProfileEditor
          profile={ownedProfile}
          owned={[{ id: 'svc-1', label: 'API — C:\\projects\\api' }]}
          access
          pending={false}
          userUnitsSupported={false}
          onSave={() => {}}
          onCancel={() => {}}
        />
      </QueryClientProvider>,
    );
    expect(ownedEditorHtml).toContain('<option value="startOwnedService" selected="">Start DevOS service</option>');
    expect(ownedEditorHtml).not.toContain('Start systemd User service');
    expect(ownedEditorHtml).not.toContain('Stop systemd User service');
    expect(ownedEditorHtml).not.toContain('Restart systemd User service');
    expect(ownedEditorHtml).not.toContain('role="alert"');
    expect(ownedEditorHtml).not.toContain('type="submit" disabled=""');

    // 2. Portable profile with a Linux user-unit step renders the step + role="alert", disables Save, and never calls listUnits('user').
    const portableProfile: Profile = {
      id: 'p-portable',
      name: 'Portable Linux',
      revision: 2,
      stepCount: 1,
      createdAt: '',
      updatedAt: '',
      steps: [{ id: 's-unit', position: 0, action: { kind: 'startUserUnit', unitName: 'demo.service' } }],
    };
    const portableEditorHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <ProfileEditor
          profile={portableProfile}
          owned={[{ id: 'svc-1', label: 'API — C:\\projects\\api' }]}
          access
          pending={false}
          userUnitsSupported={false}
          onSave={() => {}}
          onCancel={() => {}}
        />
      </QueryClientProvider>,
    );
    expect(portableEditorHtml).toContain('<option value="startOwnedService">Start DevOS service</option>');
    expect(portableEditorHtml).toContain('<option value="startUserUnit" selected="">Start systemd User service</option>');
    expect(portableEditorHtml).toContain('value="demo.service"');
    expect(portableEditorHtml).toContain('role="alert"');
    expect(portableEditorHtml).toContain('systemd user service steps are only available on Linux.');
    expect(portableEditorHtml).toContain('type="submit" disabled=""');
    expect(invoked).toEqual([]);

    // 3. StepPreview distinguishes blocked Linux user-unit step from blocked Owned Service step when userUnitsSupported === false.
    const mixedPreview: ProfilePreview = {
      profile: {
        ...portableProfile,
        stepCount: 2,
        steps: [
          { id: 's-unit', position: 0, action: { kind: 'startUserUnit', unitName: 'demo.service' } },
          { id: 's-owned', position: 1, action: { kind: 'startOwnedService', serviceId: 'svc-1' } },
        ],
      },
      sampledAt: '2026-12-06T12:00:00Z',
      previewToken: null,
      steps: [
        {
          id: 's-unit',
          position: 0,
          target: 'demo.service',
          executable: null,
          cwd: null,
          argumentCount: null,
          state: 'blocked',
          code: 'UNAVAILABLE',
        },
        {
          id: 's-owned',
          position: 1,
          target: 'svc-1',
          executable: null,
          cwd: null,
          argumentCount: null,
          state: 'blocked',
          code: 'UNAVAILABLE',
        },
      ],
    };
    const previewHtml = renderToStaticMarkup(
      <StepPreview
        preview={mixedPreview}
        owned={[{ id: 'svc-1', label: 'API — C:\\projects\\api' }]}
        stale={false}
        userUnitsSupported={false}
      />,
    );
    expect(previewHtml).toContain('systemd user services are only available on Linux.');
    expect(previewHtml).toContain('The target is missing, busy, or ineligible for this action.');

    // 4. RunDetails omits "or Linux" on Windows when failed/unconfirmed/cancelled.
    const winRun: ProfileRun = {
      runId: 'r-win',
      profileId: 'p-win',
      state: 'cancelled',
      profileName: 'Windows Dev',
      revision: 1,
      startedAt: '2026-12-06T12:00:00Z',
      endedAt: '2026-12-06T12:00:02Z',
      cancelRequestedAt: '2026-12-06T12:00:01Z',
      steps: [
        {
          id: 's1',
          position: 0,
          action: { kind: 'startOwnedService', serviceId: 'svc-1' },
          target: 'API — C:\\projects\\api',
          state: 'succeeded',
          startedAt: '2026-12-06T12:00:00Z',
          endedAt: '2026-12-06T12:00:01Z',
          reason: null,
          serviceRunId: 'run-123',
          queued: null,
        },
      ],
    };
    const runHtml = renderToStaticMarkup(<RunDetails run={winRun} stale={false} userUnitsSupported={false} />);
    expect(runHtml).toContain('Earlier changes may still be in effect. Check Services for current state.');
    expect(runHtml).not.toContain('Check Services or Linux');

    // 5. ProfilesScreen propagates cached userUnitsSupported: false to StepPreview, ProfileEditor, and RunDetails.
    const client = new QueryClient({ defaultOptions: { queries: { retryOnMount: false } } });
    client.setQueryData<ProfileList>(profileListKey, {
      profiles: [portableProfile],
      ownedServices: [{ id: 'svc-1', label: 'API — C:\\projects\\api' }],
      latestRun: { runId: winRun.runId, profileId: winRun.profileId, state: winRun.state },
      userUnitsSupported: false,
    });
    client.setQueryData<ProfilePreview>(profilePreviewKey(portableProfile.id), mixedPreview);
    client.setQueryData<ProfileRun>(profileRunKey(winRun.runId), winRun);

    const screenPreviewHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <ProfilesScreen attention="focused" initialPanel={{ kind: 'profile', id: portableProfile.id }} />
      </QueryClientProvider>,
    );
    expect(screenPreviewHtml).toContain('systemd user services are only available on Linux.');

    const screenEditHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <ProfilesScreen attention="focused" initialPanel={{ kind: 'edit', profile: portableProfile }} />
      </QueryClientProvider>,
    );
    expect(screenEditHtml).toContain('systemd user service steps are only available on Linux.');
    expect(screenEditHtml).toContain('type="submit" disabled=""');

    const screenRunHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <ProfilesScreen attention="focused" initialPanel={{ kind: 'run' }} />
      </QueryClientProvider>,
    );
    expect(screenRunHtml).toContain('Earlier changes may still be in effect. Check Services for current state.');
    expect(screenRunHtml).not.toContain('Check Services or Linux');
    expect(invoked).toEqual([]);
    client.clear();
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});
