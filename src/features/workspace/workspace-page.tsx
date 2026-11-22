import { useRef } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertCircle, FolderPlus } from 'lucide-react';
import { ProjectGitStatus } from './project-git-status';
import { ProjectEditor } from './project-editor';
import { workspaceMutationOptions, workspaceProjects } from './workspace-data';

const rootLabels = {
  missing: 'Folder missing',
  changed: 'Folder changed',
  denied: 'Access denied',
};

function displayPath(value: string) {
  return Array.from(value, (character) => {
    if (character === '\\') return '\\\\';
    const code = character.codePointAt(0)!;
    const control = code < 32 || (code >= 127 && code <= 159);
    const bidi = code === 0x061c || (code >= 0x200e && code <= 0x200f)
      || (code >= 0x202a && code <= 0x202e) || (code >= 0x2066 && code <= 0x206f);
    return control || bidi ? `\\u{${code.toString(16)}}` : character;
  }).join('');
}

export function WorkspacePage() {
  const client = useQueryClient();
  const registerButton = useRef<HTMLButtonElement>(null);
  const registry = useQuery(workspaceProjects);
  const update = useMutation(workspaceMutationOptions(client, () => registerButton.current?.focus()));

  const projects = registry.data?.projects;
  const outcome = update.data?.outcome;
  const feedback = update.isPending
    ? update.variables?.kind === 'register' ? 'Registering project…' : 'Removing project…'
    : outcome === 'alreadyRegistered' ? 'Project is already registered.'
      : outcome === 'registered' ? 'Project registered.'
        : outcome === 'removed' ? 'Project removed.' : '';

  return (
    <section>
      <header className="page-heading">
        <div>
          <h1 tabIndex={-1}>Workspace</h1>
          <p className="muted">Register local project folders.</p>
        </div>
        <button ref={registerButton} type="button" className="button primary-button"
          aria-disabled={update.isPending || !projects} onClick={() => {
            if (!update.isPending && projects) update.mutate({ kind: 'register' });
          }}>
          <FolderPlus size={16} aria-hidden="true" /> Register project
        </button>
      </header>

      {registry.isPending && <p role="status">Loading projects…</p>}
      {registry.isError && (
        <div className="workspace-feedback">
          <p role="alert">{registry.error.message}</p>
          <button type="button" className="button secondary-button" onClick={() => void registry.refetch()}
            disabled={registry.isFetching}>Try again</button>
        </div>
      )}
      {update.isError && (
        <div className="error-message" role="alert">
          <AlertCircle size={16} aria-hidden="true" />
          <p>{update.error.message}</p>
        </div>
      )}
      <p className="workspace-feedback" role="status">{feedback}</p>

      {projects?.length === 0 && (
        <div className="panel workspace-empty">
          <h2>No registered projects</h2>
          <p className="muted">Choose a project folder to add it to your workspace.</p>
        </div>
      )}
      {projects && projects.length > 0 && (
        <ul className="workspace-projects" aria-label="Registered projects">
          {projects.map((project) => (
            <li className="panel workspace-project" key={project.id}>
              <div className="workspace-project-details">
                <h2>{displayPath(project.name)}</h2>
                <p className="muted workspace-path">{displayPath(project.canonicalPath)}</p>
                {project.rootState === 'available'
                  ? project.manifests === null
                    ? <p className="muted">Manifest inspection unavailable</p>
                    : project.manifests.length > 0 && <p className="muted">{project.manifests.join(' · ')}</p>
                  : <p className="workspace-root-state">{rootLabels[project.rootState]}</p>}
                {project.rootState === 'available' && (
                  <>
                    <ProjectEditor projectId={project.id} projectName={displayPath(project.name)} />
                    <ProjectGitStatus projectId={project.id} projectName={displayPath(project.name)} />
                  </>
                )}
              </div>
              <button type="button" className="button secondary-button"
                aria-label={`Remove ${displayPath(project.name)}`}
                aria-disabled={update.isPending} onClick={() => {
                  if (!update.isPending) update.mutate({ kind: 'remove', projectId: project.id });
                }}>Remove</button>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
