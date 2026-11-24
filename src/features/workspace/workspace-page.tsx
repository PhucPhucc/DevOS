import { useEffect, useRef, useState, type KeyboardEvent, type Ref } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertCircle, Copy, ExternalLink, FolderPlus } from 'lucide-react';
import { ToolbarSlot, usePendingProjectRegistration } from '../../app/toolbar-context';
import { FilterBar } from '../../components/ui/filter-bar';
import { RefreshButton } from '../../components/ui/refresh-button';
import { InspectorPane, SplitPane } from '../../components/ui/split-pane';
import { StatusIndicator } from '../../components/ui/status-indicator';
import type { IpcError } from '../../ipc/settings';
import type { Project, RegisterResult, RemoveResult, ReverifyResult, WorkspaceAction } from '../../ipc/workspace';
import { EditorLaunchControl, EditorPicker, useProjectEditor, type EditorAction } from './project-editor';
import { ProjectGitStatus } from './project-git-status';
import { displayPath, workspaceMutationOptions, workspaceProjects, workspaceSelection } from './workspace-data';

const noProjects: Project[] = [];
const rootLabels: Record<Project['rootState'], string> = {
  available: 'Folder available',
  missing: 'Folder missing',
  changed: 'Folder changed',
  denied: 'Access denied',
  unavailable: 'Verification unavailable',
};

export type WorkspaceMutationState = {
  isPending: boolean;
  isError: boolean;
  error: IpcError | null;
  data?: RegisterResult | RemoveResult | ReverifyResult;
  variables?: WorkspaceAction;
  mutate: (action: WorkspaceAction) => void;
};

function workspaceMutationFeedback(
  isPending: boolean,
  variables: WorkspaceAction | undefined,
  outcome: (RegisterResult | RemoveResult | ReverifyResult)['outcome'] | undefined,
) {
  if (isPending) {
    switch (variables?.kind) {
      case 'register':
        return 'Registering project…';
      case 'remove':
        return 'Removing project…';
      case 'reverify':
        return 'Reverifying project folder…';
      default:
        return '';
    }
  }
  switch (outcome) {
    case 'alreadyRegistered':
      return 'Project is already registered.';
    case 'registered':
      return 'Project registered.';
    case 'removed':
      return 'Project removed.';
    case 'reverified':
      return 'Project folder reverified. Saved editor and linked services were preserved.';
    case 'cancelled':
      return variables?.kind === 'reverify'
        ? 'Folder reverification cancelled. Project state was left unchanged.'
        : '';
    default:
      return '';
  }
}

function RootStatus({ state }: { state: Project['rootState'] }) {
  return <StatusIndicator label={rootLabels[state]}
    tone={state === 'available' ? 'success' : state === 'denied' ? 'danger' : 'warning'} />;
}

async function copyPath(path: string, trigger: HTMLButtonElement) {
  try {
    if (navigator.clipboard) {
      await navigator.clipboard.writeText(path);
      return true;
    }
  } catch {
    // Some desktop WebKit contexts only expose the clipboard through the copy command.
  }
  const field = document.createElement('textarea');
  field.className = 'sr-only';
  field.value = path;
  field.readOnly = true;
  document.body.append(field);
  try {
    field.focus({ preventScroll: true });
    field.select();
    return document.execCommand('copy');
  } catch {
    return false;
  } finally {
    field.remove();
    trigger.focus({ preventScroll: true });
  }
}

function InspectorHeader({ project, headingRef }: { project: Project; headingRef: Ref<HTMLHeadingElement> }) {
  const [copied, setCopied] = useState<boolean>();
  const path = displayPath(project.canonicalPath);
  return (
    <div className="workspace-inspector-header">
      <h2 tabIndex={-1} ref={headingRef}>{displayPath(project.name)}</h2>
      <RootStatus state={project.rootState} />
      <div className="workspace-inspector-path">
        <code className="workspace-path selectable">{path}</code>
        <button type="button" className="button icon-button" aria-label="Copy path" title="Copy path"
          onClick={(event) => void copyPath(project.canonicalPath, event.currentTarget).then(setCopied)}>
          <Copy size={14} aria-hidden="true" />
        </button>
      </div>
      {copied !== undefined && <p role="status" className="muted">{copied ? 'Path copied.' : 'Could not copy the path.'}</p>}
    </div>
  );
}

export function WorkspacePage({ selectedProjectId, onSelectProject, onCloseInspector, mutationOverride }: {
  selectedProjectId?: string;
  onSelectProject?: (id: string) => void;
  onCloseInspector?: () => void;
  mutationOverride?: WorkspaceMutationState;
} = {}) {
  const client = useQueryClient();
  const registerButton = useRef<HTMLButtonElement>(null);
  const registry = useQuery(workspaceProjects);
  const update = useMutation(workspaceMutationOptions(client, () => registerButton.current?.focus()));
  const activeUpdate: WorkspaceMutationState = mutationOverride ?? update;
  const { request, choice, origin, clearChoice } = useProjectEditor();

  const [filter, setFilter] = useState('');
  const [closedProjectId, setClosedProjectId] = useState<string>();
  const rowNavigation = useRef<string | null>(null);
  const focusProject = useRef(selectedProjectId);
  const list = useRef<HTMLUListElement>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const projects = registry.data?.projects;
  const { visible, selected } = workspaceSelection(projects ?? noProjects, filter, selectedProjectId ?? closedProjectId);
  const selectedId = selected?.id;
  const inspectorClosed = closedProjectId !== undefined;
  const claimRegistration = usePendingProjectRegistration();
  const { mutate, isPending } = activeUpdate;

  useEffect(() => {
    if (registry.isPending || isPending || !claimRegistration?.()) return;
    if (projects) mutate({ kind: 'register' });
  }, [claimRegistration, isPending, mutate, projects, registry.isPending]);

  useEffect(() => {
    const local = rowNavigation.current === selectedProjectId;
    rowNavigation.current = null;
    if (!local && selectedProjectId) {
      setFilter('');
      setClosedProjectId(undefined);
      focusProject.current = selectedProjectId;
    }
  }, [selectedProjectId]);

  useEffect(() => {
    if (selectedId && focusProject.current === selectedId && heading.current) {
      heading.current.focus();
      focusProject.current = undefined;
    }
  }, [selectedId, selectedProjectId, inspectorClosed]);

  const feedback = workspaceMutationFeedback(isPending, activeUpdate.variables, activeUpdate.data?.outcome);
  const launchTargetsSelection = request.variables?.projectId === selectedId;
  const pickerProject = choice && projects?.find(({ id }) => id === choice.projectId);

  function selectProject(id: string) {
    setClosedProjectId(undefined);
    if (id === selectedProjectId) return;
    rowNavigation.current = id;
    focusProject.current = undefined;
    onSelectProject?.(id);
  }

  function updateFilter(value: string) {
    setFilter(value);
    if (selectedProjectId && workspaceSelection(projects ?? noProjects, value, selectedProjectId).selected?.id !== selectedProjectId) {
      onCloseInspector?.();
    }
  }

  function closeInspector() {
    setClosedProjectId(selectedId);
    onCloseInspector?.();
    (list.current?.querySelector<HTMLButtonElement>('button[aria-current="true"]') ?? registerButton.current)?.focus();
  }

  function onListKey(event: KeyboardEvent<HTMLUListElement>) {
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
    if (!(event.target instanceof HTMLButtonElement) || !event.target.hasAttribute('data-project-select') ||
      event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.defaultPrevented) return;
    const buttons = [...event.currentTarget.querySelectorAll<HTMLButtonElement>('[data-project-select]')];
    const index = buttons.indexOf(event.target);
    const next = buttons[index + (event.key === 'ArrowDown' ? 1 : -1)];
    event.preventDefault();
    next?.focus();
    next?.click();
  }

  function openEditor(project: Project, action: EditorAction, button?: HTMLButtonElement) {
    if (request.isPending) return;
    if (button) origin.current = button;
    request.mutate({ projectId: project.id, action });
  }

  const editorIssue = request.error?.message ?? (request.data?.outcome === 'preferenceNotSaved'
    ? 'The open request was sent, but DevOS could not save the editor choice.' : undefined);

  return (
    <section className="workspace-workbench" onKeyDown={(event) => {
      if (selected && !inspectorClosed && event.key === 'Escape' && !event.defaultPrevented && !document.querySelector('dialog[open]')) {
        event.preventDefault();
        closeInspector();
      }
    }}>
      <ToolbarSlot title="Workspace" badge={projects && (projects.length === 1 ? '1 project' : projects.length + ' projects')}>
        <RefreshButton className="workspace-refresh" aria-label="Refresh Workspace" title="Refresh Workspace (Ctrl+R)"
          disabled={registry.isFetching} onRefresh={() => registry.refetch()} />
        <button ref={registerButton} type="button" className="button primary-button"
          aria-disabled={isPending || !projects} onClick={() => {
            if (!isPending && projects) mutate({ kind: 'register' });
          }}>
          <FolderPlus size={16} aria-hidden="true" /> Register project
        </button>
      </ToolbarSlot>

      {registry.isPending && <p className="workspace-feedback" role="status">Loading projects…</p>}
      {registry.isError && (
        <div className="workspace-feedback">
          <p role="alert">{registry.error.message}</p>
          <button type="button" className="button secondary-button" onClick={() => void registry.refetch()}
            disabled={registry.isFetching}>Try again</button>
        </div>
      )}
      {activeUpdate.isError && activeUpdate.error && (
        <div className="error-message workspace-feedback" role="alert">
          <AlertCircle size={16} aria-hidden="true" />
          <p className="selectable">{activeUpdate.error.message}</p>
        </div>
      )}
      <p className="workspace-feedback" role="status">{feedback}</p>
      {selectedProjectId && projects && !projects.some(({ id }) => id === selectedProjectId) && (
        <p className="workspace-feedback" role="status">This project is no longer registered.</p>
      )}
      {editorIssue && !pickerProject && (!launchTargetsSelection || inspectorClosed) && (
        <p className="workspace-feedback" role="alert">{editorIssue}</p>
      )}

      {projects?.length === 0 && (
        <div className="workspace-empty">
          <h2>No registered projects</h2>
          <p className="muted">Choose a project folder to add it to your workspace.</p>
        </div>
      )}
      {projects && projects.length > 0 && (
        <SplitPane inspector={selected && !inspectorClosed && (
          <InspectorPane label={'Project details for ' + displayPath(selected.name)} onClose={closeInspector}>
            <div className="workspace-inspector-body" key={selected.id}>
              <InspectorHeader project={selected} headingRef={heading} />
              {selected.rootState === 'changed' && selected.canReverify === true && (
                <section className="workspace-inspector-section" aria-label="Folder verification">
                  <h3>Legacy Btrfs folder verification</h3>
                  <p className="muted">
                    The folder at this path has the same filesystem inode and creation time, but its Btrfs device ID changed (for example, after a reboot). Reverify this exact folder to upgrade its identity while keeping this project’s saved editor and linked services.
                  </p>
                  <div>
                    <button type="button" className="button primary-button"
                      aria-label={'Reverify folder for ' + displayPath(selected.name)}
                      aria-disabled={isPending}
                      aria-busy={isPending && activeUpdate.variables?.kind === 'reverify' && activeUpdate.variables.projectId === selected.id ? true : undefined}
                      onClick={() => { if (!isPending) mutate({ kind: 'reverify', projectId: selected.id }); }}>
                      Reverify folder
                    </button>
                  </div>
                </section>
              )}
              {selected.rootState === 'changed' && !selected.canReverify && (
                <section className="workspace-inspector-section" aria-label="Folder verification">
                  <h3>Folder identity changed</h3>
                  <p className="muted">
                    The folder at this path was replaced, moved, or uses a symbolic link, so its filesystem identity no longer matches the registered project. Restore the original folder at this path to regain access.
                  </p>
                </section>
              )}
              {selected.rootState === 'unavailable' && (
                <section className="workspace-inspector-section" aria-label="Folder verification">
                  <h3>Verification unavailable</h3>
                  <p className="muted">
                    DevOS could not verify this folder’s filesystem identity. Editor launch and Git status stay disabled until verification succeeds.
                  </p>
                </section>
              )}
              <section className="workspace-inspector-section">
                <h3>Editor</h3>
                <EditorLaunchControl projectName={displayPath(selected.name)} canLaunch={selected.rootState === 'available'}
                  openLabel="Open in editor" launch={{
                    isPending: request.isPending,
                    variables: launchTargetsSelection ? request.variables?.action : undefined,
                    data: launchTargetsSelection && !pickerProject ? request.data : undefined,
                    error: launchTargetsSelection && !pickerProject ? request.error : null,
                  }} onAction={(action, button) => openEditor(selected, action, button)} />
              </section>
              <section className="workspace-inspector-section">
                <h3>Git Status</h3>
                {selected.rootState === 'available'
                  ? <ProjectGitStatus projectId={selected.id} projectName={displayPath(selected.name)} />
                  : <p className="muted">Git status requires access to the registered folder.</p>}
              </section>
              <section className="workspace-inspector-section workspace-danger">
                <h3>Danger zone</h3>
                <button type="button" className="button secondary-button"
                  aria-label={'Remove ' + displayPath(selected.name)} aria-disabled={isPending}
                  onClick={() => { if (!isPending) mutate({ kind: 'remove', projectId: selected.id }); }}>Remove project</button>
              </section>
            </div>
          </InspectorPane>
        )}>
          <FilterBar search={{
            label: 'Filter projects',
            placeholder: 'Filter by name, path, or manifest…',
            value: filter,
            onValueChange: updateFilter,
          }} />
          {visible.length === 0 ? (
            <p className="workspace-empty muted" role="status">No matching projects</p>
          ) : (
            <ul className="workspace-list" aria-label="Registered projects" ref={list} onKeyDown={onListKey}>
              {visible.map((project) => {
                const name = displayPath(project.name);
                const path = displayPath(project.canonicalPath);
                const current = selectedId === project.id;
                const opening = request.isPending && request.variables?.projectId === project.id &&
                  request.variables.action.kind === 'open';
                return (
                  <li className="workspace-row" key={project.id} data-selected={current || undefined}>
                    <button type="button" className="workspace-row-select" data-project-select aria-label={name}
                      aria-current={current || undefined} tabIndex={current ? 0 : -1} onClick={() => selectProject(project.id)}>
                      <span className="workspace-row-main">
                        <span className="workspace-row-name" title={name}>{name}</span>
                        {project.rootState !== 'available' && <RootStatus state={project.rootState} />}
                        {project.manifests?.length ? (
                          <span className="workspace-manifests">
                            {project.manifests.map((manifest) => <span className="workspace-manifest" key={manifest}>{manifest}</span>)}
                          </span>
                        ) : null}
                      </span>
                      <span className="workspace-path muted" title={path}>{path}</span>
                    </button>
                    <button type="button" className="button icon-button workspace-quick-open"
                      aria-label={'Open ' + name + ' in editor'} title={'Open ' + name + ' in editor'}
                      tabIndex={current ? 0 : -1}
                      disabled={project.rootState !== 'available' || (request.isPending && !opening)}
                      aria-disabled={opening || undefined} aria-busy={opening || undefined}
                      onClick={(event) => openEditor(project, { kind: 'open' }, event.currentTarget)}>
                      <ExternalLink size={15} aria-hidden="true" />
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </SplitPane>
      )}

      {choice && pickerProject && (
        <EditorPicker key={pickerProject.id} picker={choice.picker} projectName={displayPath(pickerProject.name)}
          pending={request.isPending} error={request.error?.message}
          onChoose={(kind, appId) => openEditor(pickerProject, { kind, appId })} onCancel={clearChoice} />
      )}
    </section>
  );
}
