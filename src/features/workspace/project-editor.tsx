import { mutationOptions, useMutation } from '@tanstack/react-query';
import { ExternalLink } from 'lucide-react';
import type { IpcError } from '../../ipc/settings';
import { launchEditor, type LaunchEditorResult } from '../../ipc/workspace';

export function editorLaunchOptions() {
  return mutationOptions<LaunchEditorResult, IpcError, string>({
    mutationFn: launchEditor,
    networkMode: 'always',
    retry: false,
  });
}

export function ProjectEditor({ projectId, projectName, canLaunch }: { projectId: string; projectName: string; canLaunch: boolean }) {
  const launch = useMutation(editorLaunchOptions());
  return <EditorLaunchControl projectName={projectName} launch={launch} canLaunch={canLaunch} onOpen={() => launch.mutate(projectId)} />;
}

type LaunchFeedback = {
  isPending: boolean;
  data?: LaunchEditorResult;
  error: IpcError | null;
};

const failureLabels = {
  refusedBeforeExec: 'Launch refused before execution',
  execFailed: 'The operating system could not start the editor',
  observationFailed: 'Editor started but its exit status could not be observed',
};

function detail(value: string | string[] | null) {
  return value === null ? 'Not prepared' : JSON.stringify(value).replace(
    /[\u061c\u200e-\u200f\u202a-\u202e\u2066-\u206f]/gu,
    (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, '0')}`,
  );
}

export function EditorLaunchControl({ projectName, launch, canLaunch = true, onOpen }: {
  projectName: string;
  launch: LaunchFeedback;
  canLaunch?: boolean;
  onOpen: () => void;
}) {
  const result = launch.data;
  const failure = result?.outcome === 'failed' ? result : undefined;
  const error = failure?.error ?? launch.error;
  return (
    <div className="workspace-editor">
      <button type="button" className="button secondary-button"
        aria-label={`Open ${projectName} in editor`} disabled={launch.isPending || !canLaunch}
        onClick={onOpen}>
        <ExternalLink size={16} aria-hidden="true" /> Open in editor
      </button>
      {launch.isPending && <p role="status">Opening editor…</p>}
      {(result?.outcome === 'spawned' || result?.outcome === 'exited') && (
        <div className="muted" role="status">
          {result.outcome === 'spawned'
            ? <p>Editor process started (PID {result.pid}).</p>
            : <p>Editor process exited within 2 seconds (PID {result.pid}, {result.signal !== null ? `signal ${result.signal}` : `exit code ${result.code ?? 'unknown'}`}).</p>}
          <p>A PID or exit code 0 does not prove a window opened.</p>
        </div>
      )}
      {error && (
        <div role="alert">
          {failure && <p>{failureLabels[failure.stage]}.</p>}
          <p><code>{error.code}</code> {error.message}</p>
          {failure?.errno != null && <p className="muted">OS error number {failure.errno}</p>}
        </div>
      )}
      {result && result.outcome !== 'cancelled' && (
        <details className="workspace-launch-details">
          <summary>Launch details</summary>
          <dl>
            <dt>Executable</dt><dd><code>{detail(result.details.executable)}</code></dd>
            <dt>Argument vector</dt><dd><code>{detail(result.details.argv)}</code></dd>
            <dt>Working directory</dt><dd><code>{detail(result.details.cwd)}</code></dd>
            <dt>Environment variable names</dt><dd><code>{detail(result.details.environmentNames)}</code></dd>
          </dl>
        </details>
      )}
    </div>
  );
}
