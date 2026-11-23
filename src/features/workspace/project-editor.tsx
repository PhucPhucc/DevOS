import { useEffect, useId, useRef, useState } from 'react';
import { mutationOptions, useMutation, type UseMutationResult } from '@tanstack/react-query';
import { ExternalLink } from 'lucide-react';
import type { IpcError } from '../../ipc/settings';
import { listEditorApps, openEditor, openSavedEditor, type EditorApp, type EditorApps } from '../../ipc/workspace';

export type EditorAction =
  | { kind: 'open' | 'choose' }
  | { kind: 'once' | 'remember'; appId: string };

type EditorFeedback =
  | { outcome: 'chooseApp'; picker: EditorApps }
  | { outcome: 'requested' | 'preferenceNotSaved' };

async function launchEditor(projectId: string, action: EditorAction): Promise<EditorFeedback> {
  if (action.kind === 'once' || action.kind === 'remember') {
    const result = await openEditor(projectId, action.appId, action.kind === 'remember');
    if (result.outcome !== 'chooseApp') return { outcome: result.outcome };
  }
  if (action.kind === 'open') {
    const result = await openSavedEditor(projectId);
    if (result.outcome !== 'chooseApp') return { outcome: result.outcome };
  }
  return { outcome: 'chooseApp', picker: await listEditorApps(projectId) };
}

export function editorOptions(projectId: string) {
  return mutationOptions<EditorFeedback, IpcError, EditorAction>({
    networkMode: 'always', retry: false, mutationFn: (action) => launchEditor(projectId, action),
  });
}

export function useProjectEditor() {
  const [choice, setChoice] = useState<{ projectId: string; picker: EditorApps }>();
  const origin = useRef<HTMLButtonElement>(null);
  const request = useMutation<EditorFeedback, IpcError, { projectId: string; action: EditorAction }>({
    networkMode: 'always',
    retry: false,
    mutationFn: ({ projectId, action }) => launchEditor(projectId, action),
    onSuccess: (result, { projectId, action }) => {
      setChoice(result.outcome === 'chooseApp' ? { projectId, picker: result.picker } : undefined);
      if (result.outcome !== 'chooseApp' && (action.kind === 'once' || action.kind === 'remember')) {
        requestAnimationFrame(() => origin.current?.focus({ preventScroll: true }));
      }
    },
  });

  return { request, choice, origin, clearChoice: () => {
    setChoice(undefined);
    request.reset();
    origin.current?.focus({ preventScroll: true });
  } };
}

export function EditorLaunchControl({ projectName, canLaunch, launch, picker, onAction, onCancel, openLabel }: {
  projectName: string;
  canLaunch: boolean;
  launch: Pick<UseMutationResult<EditorFeedback, IpcError, EditorAction>, 'data' | 'error' | 'isPending' | 'variables'>;
  picker?: EditorApps;
  onAction: (action: EditorAction, button?: HTMLButtonElement) => void;
  onCancel?: () => void;
  openLabel?: string;
}) {
  const openButton = useRef<HTMLButtonElement>(null);
  const error = launch.error?.message;
  const feedback = launch.data?.outcome === 'preferenceNotSaved'
    ? 'The open request was sent, but DevOS could not save the editor choice.'
    : error;
  const opening = launch.isPending && launch.variables?.kind === 'open';
  const loadingApps = launch.isPending && launch.variables?.kind === 'choose';

  return (
    <div className="workspace-editor">
      <div className="workspace-editor-actions">
        <button ref={openButton} type="button" className="button primary-button"
          aria-label={openLabel ?? `Open ${projectName} in editor`} disabled={!canLaunch || (launch.isPending && !opening)}
          aria-disabled={opening || undefined} aria-busy={opening || undefined}
          onClick={(event) => { if (!launch.isPending) onAction({ kind: 'open' }, event.currentTarget); }}>
          <ExternalLink size={16} aria-hidden="true" /> Open in editor
        </button>
        <button type="button" className="button secondary-button" disabled={launch.isPending || !canLaunch}
          onClick={(event) => onAction({ kind: 'choose' }, event.currentTarget)}>Change editor…</button>
      </div>
      {loadingApps && !picker && <p role="status">Loading applications…</p>}
      {feedback && !picker && <p role="alert">{feedback}</p>}
      {picker && (
        <EditorPicker picker={picker} projectName={projectName} pending={launch.isPending} error={error}
          onChoose={(kind, appId) => onAction({ kind, appId })}
          onCancel={() => {
            onCancel?.();
            openButton.current?.focus();
          }} />
      )}
    </div>
  );
}

const groups = [
  ['editors', 'Editors'],
  ['folderHandlers', 'Folder handlers'],
  ['allApplications', 'All applications'],
] as const;

export function EditorPicker({ picker, projectName, pending, error, onChoose, onCancel }: {
  picker: EditorApps;
  projectName: string;
  pending: boolean;
  error?: string;
  onChoose: (kind: 'once' | 'remember', appId: string) => void;
  onCancel: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const title = useId();
  const [selected, setSelected] = useState(picker.savedAppId);

  useEffect(() => {
    dialog.current?.showModal();
  }, []);

  const cancel = () => {
    dialog.current?.close();
    onCancel();
  };

  return (
    <dialog ref={dialog} className="editor-picker" aria-labelledby={title}
      onCancel={(event) => {
        event.preventDefault();
        if (!pending) cancel();
      }}>
      <h2 id={title}>Open {projectName} with</h2>
      <div className="editor-picker-apps">
        {picker.apps.length === 0 && <p>No available applications found.</p>}
        {groups.map(([group, label]) => {
          const apps = picker.apps.filter((app) => app.group === group);
          if (apps.length === 0) return null;
          const items = apps.map((app) => (
            <AppChoice key={app.id} app={app} radioGroup={title} checked={selected === app.id}
              disabled={pending} onSelect={() => setSelected(app.id)} />
          ));
          return group === 'allApplications' ? (
            <details key={group} open={apps.some((app) => app.id === picker.savedAppId) || undefined}>
              <summary>{label}</summary>
              {items}
            </details>
          ) : (
            <section key={group}>
              <h3>{label}</h3>
              {items}
            </section>
          );
        })}
      </div>
      {pending && <p role="status">Opening editor…</p>}
      {error && <p role="alert">{error}</p>}
      <div className="editor-picker-buttons">
        <button type="button" className="button secondary-button" disabled={pending} onClick={cancel}>Cancel</button>
        <button type="button" className="button secondary-button" disabled={pending || !selected}
          onClick={() => { if (selected) onChoose('once', selected); }}>Open once</button>
        <button type="button" className="button primary-button" disabled={pending || !selected}
          onClick={() => { if (selected) onChoose('remember', selected); }}>Always for this project</button>
      </div>
    </dialog>
  );
}

function AppChoice({ app, radioGroup, checked, disabled, onSelect }: {
  app: EditorApp;
  radioGroup: string;
  checked: boolean;
  disabled: boolean;
  onSelect: () => void;
}) {
  return (
    <label className="editor-picker-app">
      <input type="radio" name={radioGroup} value={app.id} checked={checked} disabled={disabled} onChange={onSelect} />
      <span>{app.name}</span>
    </label>
  );
}
