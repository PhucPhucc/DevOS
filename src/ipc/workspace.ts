import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError } from './settings';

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

type Commands = {
  register_project: { args: Record<string, never>; result: RegisterResult };
  list_projects: { args: Record<string, never>; result: { projects: Project[] } };
  remove_project: { args: { projectId: string }; result: RemoveResult };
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
