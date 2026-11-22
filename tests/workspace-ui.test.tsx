import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { MutationObserver, QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { GitSample } from '../src/features/workspace/project-git-status';
import { workspaceMutationOptions, workspaceProjects } from '../src/features/workspace/workspace-data';
import { WorkspacePage } from '../src/features/workspace/workspace-page';
import type { IpcError } from '../src/ipc/settings';
import type { Project, RemoveResult } from '../src/ipc/workspace';

const project: Project = {
  id: '496fff6d-cf23-4f6c-9ec6-0e2008750001',
  canonicalPath: '/tmp/projects/example',
  name: 'example',
  createdAt: '2026-11-22T00:00:00.000Z',
  rootState: 'available',
  manifests: ['Cargo.toml'],
};

function renderWorkspace(client: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <WorkspacePage />
    </QueryClientProvider>,
  );
}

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
});

test('Git unavailability renders a reason without displaying zero counts', () => {
  const markup = renderToStaticMarkup(<GitSample sample={{
    state: 'unavailable', reason: 'notRepository', sampledAt: '2026-11-23T00:00:00Z',
  }} />);
  expect(markup).toContain('This folder is not a Git repository.');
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
