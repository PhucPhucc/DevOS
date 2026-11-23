import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError, type IpcError } from './settings';

export type Project = {
  id: string;
  canonicalPath: string;
  name: string;
  createdAt: string;
  rootState: 'available' | 'missing' | 'changed' | 'denied';
  manifests: Array<'Cargo.toml' | 'package.json' | 'pyproject.toml' | 'go.mod'> | null;
};

export type WorkspaceAction = { kind: 'register' } | { kind: 'remove'; projectId: string };

export type RegisterResult =
  | { outcome: 'registered' | 'alreadyRegistered'; project: Project }
  | { outcome: 'cancelled' };

export type RemoveResult = { outcome: 'removed' | 'cancelled' };
type LaunchDetails = {
  executable: string | null;
  argv: string[] | null;
  cwd: string;
  environmentNames: string[] | null;
};
export type LaunchEditorResult =
  | { outcome: 'cancelled' }
  | ({ details: LaunchDetails } & (
    | { outcome: 'spawned'; pid: number }
    | { outcome: 'exited'; pid: number; code: number | null; signal: number | null }
    | {
      outcome: 'failed';
      stage: 'refusedBeforeExec' | 'execFailed' | 'observationFailed';
      error: IpcError;
      errno: number | null;
    }
  ));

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
  get_git_status: { args: { projectId: string }; result: GitStatus };
  launch_editor: { args: { projectId: string }; result: LaunchEditorResult };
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

export function getGitStatus(projectId: string) {
  return invokeWorkspace('get_git_status', { projectId });
}

export function launchEditor(projectId: string) {
  return invokeWorkspace('launch_editor', { projectId });
}
