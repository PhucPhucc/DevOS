import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { MutationObserver, QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { EditorLaunchControl, EditorPicker, editorOptions } from '../src/features/workspace/project-editor';
import type { EditorApps } from '../src/ipc/workspace';

const apps: EditorApps = {
  savedAppId: null,
  apps: [
    { id: 'browser.desktop', name: 'Browser', group: 'allApplications' },
    { id: 'files.desktop', name: 'Files', group: 'folderHandlers' },
    { id: 'editor.desktop', name: 'Editor', group: 'editors' },
  ],
};
const projectId = '496fff6d-cf23-4f6c-9ec6-0e2008750001';

function renderPicker(picker = apps, pending = false, error?: string) {
  return renderToStaticMarkup(<EditorPicker picker={picker} projectName="example" pending={pending} error={error}
    onChoose={() => {}} onCancel={() => {}} />);
}

test('the picker groups apps, requires a choice, and disables both launch actions while pending', () => {
  const initial = renderPicker();
  expect(initial).toContain('Open example with');
  expect(initial.indexOf('Editors')).toBeLessThan(initial.indexOf('Folder handlers'));
  expect(initial.indexOf('Folder handlers')).toBeLessThan(initial.indexOf('All applications'));
  expect(initial).toContain('<details><summary>All applications');
  expect(initial).toContain('disabled="">Open once');
  expect(initial).toContain('disabled="">Always for this project');

  const selected = { ...apps, savedAppId: 'browser.desktop' };
  const saved = renderPicker(selected);
  expect(saved).toContain('<details open=""><summary>All applications');
  expect(saved).toContain('checked="" value="browser.desktop"');
  expect(saved).not.toContain('disabled="">Open once');
  expect(saved).not.toContain('disabled="">Always for this project');

  const pending = renderPicker(selected, true);
  expect(pending).toContain('disabled="">Open once');
  expect(pending).toContain('disabled="">Always for this project');
  expect(pending).toContain('role="status"');

  const failed = renderPicker(selected, false, 'The desktop could not open the project.');
  expect(failed).toContain('role="alert"');
  expect(failed).toContain('The desktop could not open the project.');
  expect(failed).not.toContain('Launch details');
  expect(renderPicker({ apps: [], savedAppId: null })).toContain('No available applications found.');
});

test('open once and always use distinct invokes, and a missing saved app opens the picker', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const client = new QueryClient();
  const observer = new MutationObserver(client, editorOptions(projectId));
  const calls: Array<{ command: string; payload: unknown }> = [];
  try {
    let savedAvailable = false;
    mockIPC((command, payload) => {
      calls.push({ command, payload });
      if (command === 'open_saved_editor') return { outcome: savedAvailable ? 'requested' : 'chooseApp' };
      if (command === 'list_editor_apps') return apps;
      return { outcome: 'requested' };
    });

    expect(await observer.mutate({ kind: 'open' })).toEqual({ outcome: 'chooseApp', picker: apps });
    expect(calls.splice(0)).toEqual([
      { command: 'open_saved_editor', payload: { projectId } },
      { command: 'list_editor_apps', payload: { projectId } },
    ]);

    for (const [kind, command] of [
      ['once', 'open_editor_once'],
      ['remember', 'open_editor_and_remember'],
    ] as const) {
      expect(await observer.mutate({ kind, appId: 'editor.desktop' })).toEqual({ outcome: 'requested' });
      expect(calls.splice(0)).toEqual([{ command, payload: { projectId, appId: 'editor.desktop' } }]);
    }

    savedAvailable = true;
    expect(await observer.mutate({ kind: 'open' })).toEqual({ outcome: 'requested' });
    expect(calls.splice(0)).toEqual([{ command: 'open_saved_editor', payload: { projectId } }]);
    expect(await observer.mutate({ kind: 'choose' })).toEqual({ outcome: 'chooseApp', picker: apps });
    expect(calls.splice(0)).toEqual([{ command: 'list_editor_apps', payload: { projectId } }]);

    const rejection = { code: 'EDITOR_APP_UNAVAILABLE', message: 'Choose another app.', retryable: true };
    mockIPC(() => Promise.reject(rejection));
    await expect(observer.mutate({ kind: 'once', appId: 'missing.desktop' })).rejects.toEqual(rejection);

    mockIPC(() => ({ outcome: 'preferenceNotSaved' }));
    expect(await observer.mutate({ kind: 'remember', appId: 'editor.desktop' })).toEqual({ outcome: 'preferenceNotSaved' });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});

test('a valid saved editor keeps the picker and layout-changing status out of the row', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const client = new QueryClient();
  const observer = new MutationObserver(client, editorOptions(projectId));
  const requested = Promise.withResolvers<void>();
  const handoff = Promise.withResolvers<{ outcome: 'requested' }>();
  const calls: Array<{ command: string; payload: unknown }> = [];
  const render = () => {
    const launch = observer.getCurrentResult();
    const picker = launch.data?.outcome === 'chooseApp' ? launch.data.picker : undefined;
    return renderToStaticMarkup(<EditorLaunchControl projectName="example" canLaunch launch={launch} picker={picker}
      onAction={() => {}} onCancel={() => {}} />);
  };
  try {
    mockIPC((command, payload) => {
      calls.push({ command, payload });
      if (command === 'open_saved_editor') {
        requested.resolve();
        return handoff.promise;
      }
      if (command === 'list_editor_apps') return apps;
    });

    const open = observer.mutate({ kind: 'open' });
    await requested.promise;
    const pending = render();
    expect(pending).toContain('aria-busy="true"');
    expect(pending).not.toContain('role="status"');
    expect(pending).not.toContain('<dialog');
    expect(pending).not.toContain('Opening editor');

    handoff.resolve({ outcome: 'requested' });
    expect(await open).toEqual({ outcome: 'requested' });
    expect(calls).toEqual([{ command: 'open_saved_editor', payload: { projectId } }]);
    const settled = render();
    expect(settled).not.toContain('<dialog');
    expect(settled).not.toContain('aria-busy');
    expect(settled).toContain('Change editor…');
    expect(settled).not.toContain('Project actions');
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});
