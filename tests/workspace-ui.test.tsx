import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { MutationObserver, QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { GitSample } from '../src/features/workspace/project-git-status';
import { displayPath, workspaceMutationOptions, workspaceProjects, workspaceSelection } from '../src/features/workspace/workspace-data';
import { WorkspacePage } from '../src/features/workspace/workspace-page';
import type { IpcError } from '../src/ipc/settings';
import type { Project, RemoveResult, ReverifyResult } from '../src/ipc/workspace';
import type { WorkspaceMutationState } from '../src/features/workspace/workspace-page';

const project: Project = {
  id: '496fff6d-cf23-4f6c-9ec6-0e2008750001',
  canonicalPath: '/tmp/projects/example',
  name: 'example',
  createdAt: '2026-11-22T00:00:00.000Z',
  rootState: 'available',
  canReverify: false,
  manifests: ['Cargo.toml'],
};

function renderWorkspace(client: QueryClient, selectedProjectId?: string, mutationOverride?: WorkspaceMutationState) {
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <WorkspacePage selectedProjectId={selectedProjectId} mutationOverride={mutationOverride} />
    </QueryClientProvider>,
  );
}

test('opening a cached project selects only that registered project in the inspector', () => {
  const client = new QueryClient();
  const second = { ...project, id: '496fff6d-cf23-4f6c-9ec6-0e2008750002', name: 'second', canonicalPath: '/tmp/projects/second' };
  client.setQueryData(workspaceProjects.queryKey, { projects: [project, second] });
  const markup = renderWorkspace(client, second.id);
  expect(markup).toContain('aria-label="second" aria-current="true"');
  expect(markup).toContain('aria-label="Project details for second"');
  expect(markup).toContain('aria-label="Open second in editor"');
  expect(markup).toContain('aria-label="Open example in editor"');
  expect(markup).toContain('aria-label="Check Git status for second"');
  expect(markup).not.toContain('aria-label="Check Git status for example"');
  expect(renderWorkspace(client)).toContain('aria-label="Project details for example"');
  expect(renderWorkspace(client, 'unknown')).toContain('This project is no longer registered.');
});

test('filtering uses name, canonical path and manifests and selects the first visible result as needed', () => {
  const second: Project = { ...project, id: 'second', name: 'Frontend', canonicalPath: '/tmp/mirrors/ui', manifests: ['package.json'] };
  const third: Project = { ...project, id: 'third', name: 'Tools', canonicalPath: '/tmp/tools', manifests: null };
  const projects = [project, second, third];
  expect(workspaceSelection(projects, '', second.id).selected).toEqual(second);
  for (const filter of [' frontend ', '/mirrors/UI', 'PACKAGE.JSON']) {
    expect(workspaceSelection(projects, filter, project.id)).toEqual({ visible: [second], selected: second });
  }
  expect(workspaceSelection(projects, 'tmp', third.id)).toEqual({ visible: projects, selected: third });
  expect(workspaceSelection(projects, 'missing', second.id)).toEqual({ visible: [], selected: undefined });
  expect(workspaceSelection(projects, '', 'removed').selected).toEqual(project);
});

test('an empty registry shows the folder registration action and empty state', () => {
  const client = new QueryClient();
  client.setQueryData(workspaceProjects.queryKey, { projects: [] });

  const markup = renderWorkspace(client);
  expect(markup).toContain('No registered projects');
  expect(markup).toContain('aria-disabled="false"');
  expect(markup).toContain('Register project');
  expect(markup).not.toContain('aria-label="Registered projects"');
});

test('registered projects render their folder, manifests, and individually named remove actions', () => {
  const client = new QueryClient();
  client.setQueryData(workspaceProjects.queryKey, {
    projects: [
      project,
      { ...project, id: '496fff6d-cf23-4f6c-9ec6-0e2008750002', name: 'private', rootState: 'denied', manifests: null },
    ],
  });

  const markup = renderWorkspace(client);
  expect(markup).toContain('aria-label="Registered projects"');
  expect(markup).toContain(project.canonicalPath);
  expect(markup).toContain('Cargo.toml');
  expect(markup).toContain('aria-label="Remove example"');
  expect(markup).toContain('aria-label="Check Git status for example"');
  expect(markup).toContain('aria-label="Open example in editor"');
  expect(markup).not.toContain('Sampled');
  expect(markup).toContain('Access denied');
  expect(markup).not.toContain('No registered projects');
});

test('Git renders measured zero and unknown divergence distinctly', () => {
  const sampledAt = '2026-11-23T00:00:00Z';
  const markup = renderToStaticMarkup(<GitSample sample={{
    state: 'available', sampledAt, branch: 'main', detached: false, unborn: false,
    ahead: null, behind: 0, staged: 0, unstaged: 1, untracked: 2, conflicted: 0, excludedPaths: 1,
  }} />);
  expect(markup).toContain('<dt>Ahead</dt><dd>Unknown</dd>');
  expect(markup).toContain('<dt>Behind</dt><dd>0</dd>');
  expect(markup).toContain('1 tracked environment path excluded');
  expect(markup).toContain(`dateTime="${sampledAt}"`);
  expect(markup).toContain('2026-11-23 00:00:00 UTC');
});

test('Git unavailability renders a reason without displaying zero counts', () => {
  const markup = renderToStaticMarkup(<GitSample sample={{
    state: 'unavailable', reason: 'notRepository', sampledAt: '2026-11-23T00:00:00Z',
  }} />);
  expect(markup).toContain('This folder is not a Git repository.');
  expect(markup).toContain('2026-11-23 00:00:00 UTC');
  expect(markup).not.toContain('<dt>');
});

test('a failed list shows an alert and retry instead of the empty state', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retryOnMount: false } } });
  const denied: IpcError = { code: 'PERMISSION_DENIED', message: 'Workspace storage is inaccessible.', retryable: false };
  const failed = client.fetchQuery({
    ...workspaceProjects,
    queryFn: () => Promise.reject(denied),
  });
  await expect(failed).rejects.toEqual(denied);

  const markup = renderWorkspace(client);
  expect(markup).toContain('<p role="alert">Workspace storage is inaccessible.</p>');
  expect(markup).toContain('Try again');
  expect(markup).not.toContain('No registered projects');
});

test('remove sends only the project ID and keeps the row until native confirmation succeeds', async () => {
  const client = new QueryClient();
  client.setQueryData(workspaceProjects.queryKey, { projects: [project] });

  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  try {
    const action = { kind: 'remove', projectId: project.id } as const;
    const observer = new MutationObserver(client, workspaceMutationOptions(client, () => {}));

    for (const outcome of ['cancelled', 'removed'] as const) {
      const response = Promise.withResolvers<RemoveResult>();
      const invoked = Promise.withResolvers<{ command: string; payload: unknown }>();
      mockIPC((command, payload) => {
        invoked.resolve({ command, payload });
        return response.promise;
      });
      const removal = observer.mutate(action);
      expect(await invoked.promise).toEqual({ command: 'remove_project', payload: { projectId: project.id } });
      expect(observer.getCurrentResult().isPending).toBe(true);
      expect(renderWorkspace(client)).toContain('aria-label="Remove example"');

      response.resolve({ outcome });
      await expect(removal).resolves.toEqual({ outcome });
      if (outcome === 'cancelled') {
        expect(renderWorkspace(client)).toContain('aria-label="Remove example"');
      } else {
        expect(renderWorkspace(client)).toContain('No registered projects');
      }
    }
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});

test('unavailable root state renders warning label and disables editor and git actions', () => {
  const client = new QueryClient();
  const unavailableProject: Project = { ...project, rootState: 'unavailable' };
  client.setQueryData(workspaceProjects.queryKey, { projects: [unavailableProject] });

  const markup = renderWorkspace(client, unavailableProject.id);
  expect(markup).toContain('Verification unavailable');
  expect(markup).toContain('data-tone="warning"');
  expect(markup).toContain('Git status requires access to the registered folder.');
  expect(markup).toContain('aria-label="Open in editor" disabled=""');
  expect(markup).not.toContain('Reverify folder');
});

test('changed project without reverify eligibility hides Reverify folder and shows replacement guidance', () => {
  const client = new QueryClient();
  const replacedProject: Project = { ...project, rootState: 'changed', canReverify: false };
  client.setQueryData(workspaceProjects.queryKey, { projects: [replacedProject] });

  const markup = renderWorkspace(client, replacedProject.id);
  expect(markup).toContain('Folder changed');
  expect(markup).toContain('Folder identity changed');
  expect(markup).toContain('replaced, moved, or uses a symbolic link');
  expect(markup).not.toContain('Reverify folder');
  expect(markup).not.toContain('Remove and register again');
  expect(markup).not.toContain('delete');
  expect(markup).toContain('aria-label="Open in editor" disabled=""');
});

test('eligible legacy Btrfs changed project shows Reverify folder and handles pending, cancelled, error, and reverified states', async () => {
  const client = new QueryClient();
  const changedProject: Project = { ...project, rootState: 'changed', canReverify: true };
  const reverifiedProject: Project = { ...project, rootState: 'available', canReverify: false };
  client.setQueryData(workspaceProjects.queryKey, { projects: [changedProject] });
  client.setQueryData(['services', 'definitions'], { services: [] });

  const initialMarkup = renderWorkspace(client, changedProject.id);
  expect(initialMarkup).toContain('Folder changed');
  expect(initialMarkup).toContain('Legacy Btrfs folder verification');
  expect(initialMarkup).toContain('Btrfs device ID changed');
  expect(initialMarkup).toContain('Reverify folder');
  expect(initialMarkup).toContain('aria-label="Open in editor" disabled=""');

  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const invalidated: string[][] = [];
  const originalInvalidate = client.invalidateQueries.bind(client);
  client.invalidateQueries = ((filters?: { queryKey?: unknown }) => {
    if (Array.isArray(filters?.queryKey)) {
      invalidated.push(filters.queryKey.map(String));
    }
    return originalInvalidate(filters as Parameters<QueryClient['invalidateQueries']>[0]);
  }) as QueryClient['invalidateQueries'];

  try {
    const observer = new MutationObserver(client, workspaceMutationOptions(client, () => {}));

    // Pending and cancelled
    const cancelResponse = Promise.withResolvers<ReverifyResult>();
    const cancelInvoked = Promise.withResolvers<{ command: string; payload: unknown }>();
    mockIPC((command, payload) => {
      cancelInvoked.resolve({ command, payload });
      return cancelResponse.promise;
    });
    const cancelledRun = observer.mutate({ kind: 'reverify', projectId: changedProject.id });
    expect(await cancelInvoked.promise).toEqual({ command: 'reverify_project', payload: { projectId: changedProject.id } });
    const pendingMarkup = renderWorkspace(client, changedProject.id, observer.getCurrentResult());
    expect(pendingMarkup).toContain('Reverifying project folder…');
    expect(pendingMarkup).toContain('aria-busy="true"');

    cancelResponse.resolve({ outcome: 'cancelled' });
    await expect(cancelledRun).resolves.toEqual({ outcome: 'cancelled' });
    const cancelledMarkup = renderWorkspace(client, changedProject.id, observer.getCurrentResult());
    expect(cancelledMarkup).toContain('Folder reverification cancelled. Project state was left unchanged.');
    expect(cancelledMarkup).toContain('Folder changed');
    expect(cancelledMarkup).toContain('Reverify folder');
    expect(invalidated).toEqual([]);

    // Distinct recovery errors: wrong folder, folder replaced/symlink, concurrent conflict
    const recoveryErrors: IpcError[] = [
      {
        code: 'PROJECT_ROOT_CHANGED',
        message: `The selected folder does not match this project's registered path. Select this exact folder again: ${changedProject.canonicalPath}`,
        retryable: true,
      },
      {
        code: 'PROJECT_ROOT_CHANGED',
        message: 'The folder at the registered path was replaced or uses a symbolic link (its inode or creation time no longer matches). Restore the original folder before reverifying.',
        retryable: false,
      },
      {
        code: 'UNAVAILABLE',
        message: 'This project record changed while reverification was in progress. Refresh Workspace to view the latest status.',
        retryable: true,
      },
    ];
    for (const recoveryError of recoveryErrors) {
      mockIPC(() => Promise.reject(recoveryError));
      await expect(observer.mutate({ kind: 'reverify', projectId: changedProject.id })).rejects.toEqual(recoveryError);
      const errorMarkup = renderWorkspace(client, changedProject.id, observer.getCurrentResult());
      expect(errorMarkup).toContain('role="alert"');
      expect(errorMarkup).toContain(recoveryError.message.replaceAll("'", '&#x27;'));
      expect(errorMarkup).toContain('Folder changed');
      expect(invalidated).toEqual([]);
    }

    // Reverified state updates cache and invalidates workspace & service definitions
    mockIPC(() => Promise.resolve({ outcome: 'reverified', project: reverifiedProject } satisfies ReverifyResult));
    await expect(observer.mutate({ kind: 'reverify', projectId: changedProject.id })).resolves.toEqual({
      outcome: 'reverified',
      project: reverifiedProject,
    });
    const reverifiedMarkup = renderWorkspace(client, changedProject.id, observer.getCurrentResult());
    expect(reverifiedMarkup).toContain('Project folder reverified. Saved editor and linked services were preserved.');
    expect(reverifiedMarkup).toContain('Folder available');
    expect(reverifiedMarkup).not.toContain('Reverify folder');
    expect(invalidated).toEqual([
      ['services', 'definitions'],
      ['workspace', 'projects'],
    ]);
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});

test('removing a project invalidates service runs and removes cached project script suggestions', async () => {
  const client = new QueryClient();
  const otherProjectId = '496fff6d-cf23-4f6c-9ec6-0e2008750099';
  client.setQueryData(workspaceProjects.queryKey, { projects: [project] });
  client.setQueryData(['services', 'definitions'], {
    services: [
      { id: 'svc-removed', projectId: project.id },
      { id: 'svc-kept', projectId: otherProjectId },
    ],
  });
  client.setQueryData(['services', 'runs'], {
    runs: [
      { runId: 'run-removed', serviceId: 'svc-removed' },
      { runId: 'run-kept', serviceId: 'svc-kept' },
    ],
    supervisorAvailable: true,
    supervisorIssue: null,
  });
  client.setQueryData(['services', 'scripts', project.id], {
    projectId: project.id,
    status: 'available',
    runner: 'bun',
    runnerSource: 'default',
    suggestions: [],
  });
  client.setQueryData(['services', 'scripts', otherProjectId], {
    projectId: otherProjectId,
    status: 'available',
    runner: 'bun',
    runnerSource: 'default',
    suggestions: [],
  });

  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const invalidated: string[][] = [];
  const originalInvalidate = client.invalidateQueries.bind(client);
  client.invalidateQueries = ((filters?: { queryKey?: unknown }) => {
    if (Array.isArray(filters?.queryKey)) {
      invalidated.push(filters.queryKey.map(String));
    }
    return originalInvalidate(filters as Parameters<QueryClient['invalidateQueries']>[0]);
  }) as QueryClient['invalidateQueries'];

  try {
    const observer = new MutationObserver(client, workspaceMutationOptions(client, () => {}));
    mockIPC(() => Promise.resolve({ outcome: 'removed' } satisfies RemoveResult));
    await expect(observer.mutate({ kind: 'remove', projectId: project.id })).resolves.toEqual({
      outcome: 'removed',
    });

    expect({
      removedProjectScripts: client.getQueryData(['services', 'scripts', project.id]),
      otherProjectScriptsDefined: client.getQueryData(['services', 'scripts', otherProjectId]) !== undefined,
      remainingRunIds: (client.getQueryData<{ runs: { runId: string }[] }>(['services', 'runs'])?.runs ?? []).map(
        (run) => run.runId,
      ),
      invalidatedRuns: invalidated.some((key) => key.length === 2 && key[0] === 'services' && key[1] === 'runs'),
    }).toEqual({
      removedProjectScripts: undefined,
      otherProjectScriptsDefined: true,
      remainingRunIds: ['run-kept'],
      invalidatedRuns: true,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});

test('displayPath preserves Windows drive separators while escaping literal unicode spoofs and controls', () => {
  expect(displayPath('C:\\Users\\dev\\DevOS')).toBe('C:\\Users\\dev\\DevOS');
  expect(displayPath('C:\\Users\\dev\\spoof\\u{202e}\n\u{202e}')).toBe(
    'C:\\Users\\dev\\spoof\\u{5c}u{202e}\\u{a}\\u{202e}',
  );
  expect(displayPath('/tmp/a\\b\n\u{202e}')).toBe('/tmp/a\\\\b\\u{a}\\u{202e}');

  const client = new QueryClient();
  const winProject: Project = {
    ...project,
    canonicalPath: 'C:\\Users\\dev\\DevOS',
    name: 'DevOS',
  };
  client.setQueryData(workspaceProjects.queryKey, { projects: [winProject] });
  const markup = renderWorkspace(client, winProject.id);
  expect(markup).toContain('C:\\Users\\dev\\DevOS');
  expect(markup).not.toContain('C:\\\\Users');
});
