import { skipToken, useIsMutating, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { GitBranch } from 'lucide-react';
import type { IpcError } from '../../ipc/settings';
import { getGitStatus, type GitStatus, type GitUnavailableReason } from '../../ipc/workspace';

const unavailable: Record<GitUnavailableReason, string> = {
  notRepository: 'This folder is not a Git repository.',
  accessDenied: 'DevOS cannot read this Git repository. Check the folder permissions.',
  engineUnavailable: 'The Git status worker or its Linux sandbox is unavailable.',
  unsupportedRepository: 'This Git repository layout is unsupported.',
  gitFile: 'This folder uses a Git file, as linked worktrees and submodule checkouts do.',
  externalObjectStore: 'This repository uses an alternate Git object store.',
  submodulesUnsupported: 'This repository tracks submodules. Git status for submodules is unavailable.',
  timedOut: 'Git status timed out. Try again.',
  outputLimit: 'The Git status response exceeded its size limit.',
  readFailed: 'DevOS could not read this Git repository.',
};

export function GitSample({ sample }: { sample: GitStatus }) {
  return (
    <div className="workspace-git-sample">
      {sample.state === 'unavailable' ? (
        <p className="workspace-root-state">{unavailable[sample.reason]}</p>
      ) : (
        <>
          <dl className="workspace-git-counts tabular">
            <div className="workspace-git-branch"><dt>Branch</dt><dd>{sample.detached ? 'Detached HEAD' : sample.branch ?? 'Branch unknown'}{sample.unborn && ' · No commits yet'}</dd></div>
            <div><dt>Staged</dt><dd>{sample.staged}</dd></div>
            <div><dt>Unstaged</dt><dd>{sample.unstaged}</dd></div>
            <div><dt>Untracked</dt><dd>{sample.untracked}</dd></div>
            <div><dt>Conflicted</dt><dd>{sample.conflicted}</dd></div>
            <div><dt>Ahead</dt><dd>{sample.ahead ?? 'Unknown'}</dd></div>
            <div><dt>Behind</dt><dd>{sample.behind ?? 'Unknown'}</dd></div>
          </dl>
          {sample.excludedPaths > 0 ? (
            <p className="muted">
              {sample.excludedPaths === 1 ? '1 tracked environment path excluded' : `${sample.excludedPaths} tracked environment paths excluded`} from these counts (<code>.env</code>, <code>.env.*</code>).
            </p>
          ) : <p className="muted"><code>.env</code> and <code>.env.*</code> paths are excluded from these counts.</p>}
        </>
      )}
      <p className="muted tabular">Sampled <time dateTime={sample.sampledAt} title={sample.sampledAt}>
        {sample.sampledAt.slice(0, 19).replace('T', ' ')} UTC
      </time></p>
    </div>
  );
}

export function ProjectGitStatus({ projectId, projectName }: { projectId: string; projectName: string }) {
  const client = useQueryClient();
  const key = ['workspace', 'git', projectId] as const;
  const { data } = useQuery<GitStatus>({ queryKey: key, queryFn: skipToken });
  const pending = useIsMutating({ mutationKey: key, exact: true }) > 0;
  const sample = useMutation<GitStatus, IpcError, string>({
    mutationKey: key,
    mutationFn: getGitStatus,
    networkMode: 'always',
    retry: false,
    onSuccess: (result) => { client.setQueryData(key, result); },
  });
  const label = data ? 'Refresh Git status' : 'Check Git status';

  return (
    <div className="workspace-git">
      <button type="button" className="button secondary-button" aria-label={`${label} for ${projectName}`}
        disabled={pending} onClick={() => {
          if (!client.isMutating({ mutationKey: key, exact: true })) sample.mutate(projectId);
        }}>
        <GitBranch size={16} aria-hidden="true" /> {label}
      </button>
      <div role="status">
        {pending && <p>Checking Git status…</p>}
        {data && <GitSample sample={data} />}
      </div>
      {sample.isError && <p role="alert">{sample.error.message}</p>}
    </div>
  );
}
