import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError } from './settings';

export type Project = {
  id: string;
  canonicalPath: string;
  name: string;
  createdAt: string;
  rootState: 'available' | 'missing' | 'changed' | 'denied' | 'unavailable';
  canReverify?: boolean;
  manifests: Array<'Cargo.toml' | 'package.json' | 'pyproject.toml' | 'go.mod'> | null;
};

export type WorkspaceAction =
  | { kind: 'register' }
  | { kind: 'remove'; projectId: string }
  | { kind: 'reverify'; projectId: string };

export type RegisterResult =
  | { outcome: 'registered' | 'alreadyRegistered'; project: Project }
  | { outcome: 'cancelled' };

export type RemoveResult = { outcome: 'removed' | 'cancelled' };

export type ReverifyResult =
  | { outcome: 'reverified'; project: Project }
  | { outcome: 'cancelled' };
export type EditorApp = {
  id: string;
  name: string;
  group: 'editors' | 'folderHandlers' | 'allApplications';
};

export type EditorApps = { apps: EditorApp[]; savedAppId: string | null };
export type OpenEditorResult = { outcome: 'requested' | 'chooseApp' | 'preferenceNotSaved' };

export type GitUnavailableReason =
  | 'notRepository' | 'accessDenied' | 'engineUnavailable' | 'unsupportedRepository'
  | 'gitFile' | 'externalObjectStore' | 'submodulesUnsupported'
  | 'timedOut' | 'outputLimit' | 'readFailed';

export type GitStatus = { sampledAt: string } & (
  | { state: 'unavailable'; reason: GitUnavailableReason }
  | {
    state: 'available';
    branch: string | null;
    detached: boolean;
    unborn: boolean;
    ahead: number | null;
    behind: number | null;
    staged: number;
    unstaged: number;
    untracked: number;
    conflicted: number;
    excludedPaths: number;
  }
);

type Commands = {
  register_project: { args: Record<string, never>; result: RegisterResult };
  list_projects: { args: Record<string, never>; result: { projects: Project[] } };
  remove_project: { args: { projectId: string }; result: RemoveResult };
  reverify_project: { args: { projectId: string }; result: ReverifyResult };
  get_git_status: { args: { projectId: string }; result: GitStatus };
  list_editor_apps: { args: { projectId: string }; result: EditorApps };
  open_editor_once: { args: { projectId: string; appId: string }; result: OpenEditorResult };
  open_editor_and_remember: { args: { projectId: string; appId: string }; result: OpenEditorResult };
  open_saved_editor: { args: { projectId: string }; result: OpenEditorResult };
};

async function invokeWorkspace<T extends keyof Commands>(command: T, args: Commands[T]['args']): Promise<Commands[T]['result']> {
  try {
    return await invoke<Commands[T]['result']>(command, args);
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the workspace request.');
  }
}

export function listProjects() {
  return invokeWorkspace('list_projects', {});
}

export function registerProject() {
  return invokeWorkspace('register_project', {});
}

export function removeProject(projectId: string) {
  return invokeWorkspace('remove_project', { projectId });
}

export function reverifyProject(projectId: string) {
  return invokeWorkspace('reverify_project', { projectId });
}

export function getGitStatus(projectId: string) {
  return invokeWorkspace('get_git_status', { projectId });
}

export function listEditorApps(projectId: string) {
  return invokeWorkspace('list_editor_apps', { projectId });
}

export function openEditor(projectId: string, appId: string, remember: boolean) {
  return invokeWorkspace(remember ? 'open_editor_and_remember' : 'open_editor_once', { projectId, appId });
}

export function openSavedEditor(projectId: string) {
  return invokeWorkspace('open_saved_editor', { projectId });
}
