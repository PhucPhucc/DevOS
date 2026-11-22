import { mutationOptions, queryOptions, type QueryClient } from '@tanstack/react-query';
import type { IpcError } from '../../ipc/settings';
import {
  listProjects, registerProject, removeProject,
  type Project, type RegisterResult, type RemoveResult, type WorkspaceAction,
} from '../../ipc/workspace';

export const workspaceProjects = queryOptions<{ projects: Project[] }, IpcError>({
  queryKey: ['workspace', 'projects'],
  queryFn: listProjects,
  networkMode: 'always',
  retry: (attempt, error) => attempt < 2 && error.retryable,
});

export function workspaceMutationOptions(client: QueryClient, onRemoved: () => void) {
  const { queryKey } = workspaceProjects;
  return mutationOptions<RegisterResult | RemoveResult, IpcError, WorkspaceAction>({
    networkMode: 'always',
    retry: false,
    mutationFn: (action) => action.kind === 'register' ? registerProject() : removeProject(action.projectId),
    onSuccess: async (result, action) => {
      if (result.outcome === 'cancelled') return;
      await client.cancelQueries({ queryKey });
      client.setQueryData(queryKey, (previous) => {
        const projects = previous?.projects ?? [];
        if ('project' in result) {
          const { project } = result;
          const updated = [...projects.filter(({ id }) => id !== project.id), project];
          updated.sort((left, right) => left.createdAt.localeCompare(right.createdAt) || left.id.localeCompare(right.id));
          return { projects: updated };
        }
        if (action.kind === 'remove') {
          return { projects: projects.filter(({ id }) => id !== action.projectId) };
        }
        return previous;
      });
      if (result.outcome === 'removed') onRemoved();
      await client.invalidateQueries({ queryKey });
    },
  });
}
