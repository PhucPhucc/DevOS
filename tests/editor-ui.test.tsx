import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { MutationObserver, QueryClient } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { EditorLaunchControl, editorLaunchOptions } from '../src/features/workspace/project-editor';
import type { LaunchEditorResult } from '../src/ipc/workspace';

const details = {
  executable: '/usr/share/code/code',
  argv: ['/usr/share/code/code', '--', '.'],
  cwd: '/tmp/devos-test2',
  environmentNames: ['PATH', 'HOME', 'WAYLAND_DISPLAY'],
};

const projectId = '496fff6d-cf23-4f6c-9ec6-0e2008750001';

test('the project row reports native editor refusals and launch outcomes', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const client = new QueryClient();
  const observer = new MutationObserver(client, editorLaunchOptions());
  const render = () => renderToStaticMarkup(
    <EditorLaunchControl projectName="example" launch={observer.getCurrentResult()} onOpen={() => {}} />,
  );
  try {
    const idle = render();
    expect(idle).toContain('Open example in editor');
    expect(idle).not.toContain('disabled');
    expect(idle).not.toContain('Editor process started');

    for (const result of [
      { outcome: 'cancelled' },
      { outcome: 'spawned', pid: 42, details },
      { outcome: 'exited', pid: 43, code: 0, signal: null, details },
      { outcome: 'exited', pid: 44, code: null, signal: 15, details },
    ] satisfies LaunchEditorResult[]) {
      const response = Promise.withResolvers<LaunchEditorResult>();
      const invoked = Promise.withResolvers<{ command: string; payload: unknown }>();
      mockIPC((command, payload) => {
        invoked.resolve({ command, payload });
        return response.promise;
      });
      const launch = observer.mutate(projectId);
      expect(await invoked.promise).toEqual({ command: 'launch_editor', payload: { projectId } });
      const pending = render();
      expect(pending).toContain('disabled=""');
      expect(pending).toContain('Opening editor');
      expect(pending).not.toContain('Editor process started');

      response.resolve(result);
      await launch;
      const settled = render();
      expect(settled).not.toContain('disabled');
      expect(settled).not.toContain('Opening editor');
      if (result.outcome === 'cancelled') {
        expect(settled).not.toContain('role="status"');
        expect(settled).not.toContain('role="alert"');
        expect(settled).not.toContain('Launch details');
      } else {
        expect(settled).toContain('role="status"');
        expect(settled).toContain(`PID ${result.pid}`);
        expect(settled).toContain('A PID or exit code 0 does not prove a window opened.');
        expect(settled).toContain('Launch details');
        expect(settled).toContain('/usr/share/code/code');
        expect(settled).toContain('/tmp/devos-test2');
        expect(settled).toContain('WAYLAND_DISPLAY');
        if (result.outcome === 'exited') {
          expect(settled).toContain(result.signal === null ? 'exit code 0' : 'signal 15');
        }
      }
    }

    for (const [code, stage] of [
      ['EDITOR_WRITABLE', 'refusedBeforeExec'],
      ['EDITOR_SET_ID', 'refusedBeforeExec'],
      ['EDITOR_FILE_CAPABILITIES', 'refusedBeforeExec'],
      ['EDITOR_CAPABILITY_CHECK_FAILED', 'refusedBeforeExec'],
      ['EDITOR_CHANGED', 'refusedBeforeExec'],
      ['EDITOR_LAUNCH_FAILED', 'execFailed'],
      ['EDITOR_OBSERVATION_FAILED', 'observationFailed'],
    ] as const) {
      const error = { code, message: 'Fixture editor error', retryable: false };
      const refusalDetails = stage === 'refusedBeforeExec' ? { ...details, environmentNames: null } : details;
      mockIPC(() => ({
        outcome: 'failed', stage, error, errno: stage === 'execFailed' ? 8 : null, details: refusalDetails,
      }));
      await observer.mutate(projectId);
      const failed = render();
      expect(failed).toContain('role="alert"');
      expect(failed).toContain(`<code>${code}</code>`);
      expect(failed).toContain('Fixture editor error');
      expect(failed).toContain('Launch details');
      if (stage === 'refusedBeforeExec') {
        expect(failed).toContain('Launch refused before execution');
        expect(failed).toContain('Not prepared');
      }
      if (stage === 'execFailed') expect(failed).toContain('OS error number 8');
      expect(failed).not.toContain('Editor process started (PID');
    }

    for (const code of ['EDITOR_NOT_FOUND', 'EDITOR_INVALID', 'EDITOR_CHANGED', 'EDITOR_LAUNCH_FAILED', 'PERMISSION_DENIED'] as const) {
      const error = { code, message: `Fixture launch error ${code}`, retryable: false };
      mockIPC(() => Promise.reject(error));
      await expect(observer.mutate(projectId)).rejects.toEqual(error);
      const failed = render();
      expect(failed).toContain('role="alert"');
      expect(failed).toContain(`<code>${code}</code>`);
      expect(failed).toContain(error.message);
      expect(failed).not.toContain('Editor process started');
      expect(failed).not.toContain('disabled');
    }
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    client.clear();
  }
});
