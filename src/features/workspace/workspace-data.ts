import { mutationOptions, queryOptions, type QueryClient } from '@tanstack/react-query';
import type { ServiceDefinition, ServiceRunList } from '../../ipc/services';
import type { IpcError } from '../../ipc/settings';
import {
  listProjects, registerProject, removeProject, reverifyProject,
  type Project, type RegisterResult, type RemoveResult, type ReverifyResult, type WorkspaceAction,
} from '../../ipc/workspace';

export function displayPath(value: string) {
  const isWindowsDrive = /^[A-Za-z]:\\/.test(value);
  let display = '';
  for (let index = 0; index < value.length; index += 1) {
    const code = value.codePointAt(index)!;
    const character = String.fromCodePoint(code);
    if (code > 0xffff) index += 1;

    if (character === '\\') {
      if (isWindowsDrive) {
        display += value.startsWith('\\u{', index) ? '\\u{5c}' : '\\';
      } else {
        display += '\\\\';
      }
      continue;
    }

    const control = code < 32 || (code >= 127 && code <= 159);
    const bidi = code === 0x061c || (code >= 0x200e && code <= 0x200f)
      || (code >= 0x202a && code <= 0x202e) || (code >= 0x2066 && code <= 0x206f);
    display += control || bidi ? `\\u{${code.toString(16)}}` : character;
  }
  return display;
}

export function workspaceSelection(projects: readonly Project[], search: string, selectedId?: string): {
  visible: readonly Project[];
  selected: Project | undefined;
} {
  const query = search.trim().toLowerCase();
  const visible = query ? projects.filter(({ name, canonicalPath, manifests }) =>
    [name, canonicalPath, ...(manifests ?? [])].some((value) => value.toLowerCase().includes(query)),
  ) : projects;

  return { visible, selected: visible.find(({ id }) => id === selectedId) ?? visible[0] };
}

export const workspaceProjects = queryOptions<{ projects: Project[] }, IpcError>({
  queryKey: ['workspace', 'projects'],
  queryFn: listProjects,
  networkMode: 'always',
  retry: (attempt, error) => attempt < 2 && error.retryable,
});

export function workspaceMutationOptions(client: QueryClient, onRemoved: () => void) {
  const { queryKey } = workspaceProjects;
  return mutationOptions<RegisterResult | RemoveResult | ReverifyResult, IpcError, WorkspaceAction>({
    networkMode: 'always',
    retry: false,
    mutationFn: (action) => {
      switch (action.kind) {
        case 'register':
          return registerProject();
        case 'remove':
          return removeProject(action.projectId);
        case 'reverify':
          return reverifyProject(action.projectId);
      }
    },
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
      if (result.outcome === 'removed' && action.kind === 'remove') {
        const cachedServices = client.getQueryData<{ services: ServiceDefinition[] }>(['services', 'definitions'])?.services;
        if (cachedServices) {
          const removedServiceIds = new Set(
            cachedServices
              .filter((service) => service.projectId === action.projectId)
              .map((service) => service.id),
          );
          if (removedServiceIds.size > 0) {
            client.setQueryData<ServiceRunList>(['services', 'runs'], (previous) =>
              previous
                ? {
                    ...previous,
                    runs: previous.runs.filter((run) => !removedServiceIds.has(run.serviceId)),
                  }
                : previous,
            );
          }
        } else {
          client.removeQueries({ queryKey: ['services', 'runs'] });
        }
        client.removeQueries({ queryKey: ['services', 'scripts', action.projectId] });
        client.removeQueries({ queryKey: ['services', 'logs'] });
        client.removeQueries({ queryKey: ['services', 'run-logs-lru'] });
        client.removeQueries({ queryKey: ['services', 'run-logs-status'] });
        onRemoved();
        await client.invalidateQueries({ queryKey: ['services', 'runs'] });
      }
      if (result.outcome === 'removed' || result.outcome === 'reverified') {
        await client.invalidateQueries({ queryKey: ['services', 'definitions'] });
      }
      await client.invalidateQueries({ queryKey });
    },
  });
}
