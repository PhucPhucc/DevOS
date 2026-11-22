import { useMutation } from '@tanstack/react-query';
import { ExternalLink } from 'lucide-react';
import type { IpcError } from '../../ipc/settings';
import { launchEditor, type LaunchEditorResult } from '../../ipc/workspace';

export function ProjectEditor({ projectId, projectName }: { projectId: string; projectName: string }) {
  const launch = useMutation<LaunchEditorResult, IpcError, string>({
    mutationFn: launchEditor,
    networkMode: 'always',
    retry: false,
  });

  return (
    <div className="workspace-editor">
      <button type="button" className="button secondary-button"
        aria-label={`Open ${projectName} in editor`} disabled={launch.isPending}
        onClick={() => launch.mutate(projectId)}>
        <ExternalLink size={16} aria-hidden="true" /> Open in editor
      </button>
      {launch.isPending && <p role="status">Opening editor…</p>}
      {launch.data?.outcome === 'spawned' && <p className="muted" role="status">Editor process started.</p>}
      {launch.isError && <p role="alert">{launch.error.message}</p>}
    </div>
  );
}
