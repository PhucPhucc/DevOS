import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { MutationObserver, QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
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
  expect(markup).toContain('Access denied');
  expect(markup).not.toContain('No registered projects');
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
