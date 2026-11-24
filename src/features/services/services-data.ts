import { queryOptions } from '@tanstack/react-query';
import {
  listServiceDefinitions,
  suggestProjectScripts,
  type ApprovalStatus,
  type ManifestReadStatus,
  type ProjectScripts,
  type ServiceDefinition,
  type ServiceMutationResult,
} from '../../ipc/services';
import type { IpcError } from '../../ipc/settings';

export const serviceDefinitionsQuery = queryOptions<{ services: ServiceDefinition[] }, IpcError>({
  queryKey: ['services', 'definitions'],
  queryFn: listServiceDefinitions,
  networkMode: 'always',
  retry: (attempt, error) => attempt < 2 && error.retryable,
});

export function projectScriptsQuery(projectId: string) {
  return queryOptions<ProjectScripts, IpcError>({
    queryKey: ['services', 'scripts', projectId],
    queryFn: () => suggestProjectScripts(projectId),
    networkMode: 'always',
    retry: false,
  });
}

export const approvalStatusMeta: Record<
  ApprovalStatus,
  { label: string; tone: 'success' | 'warning' | 'danger' | 'neutral'; detail: string }
> = {
  approved: {
    label: 'Approved',
    tone: 'success',
    detail: 'Definition matches the native approval record.',
  },
  scriptChanged: {
    label: 'Script changed',
    tone: 'warning',
    detail: 'The package.json script text changed since it was approved.',
  },
  scriptRemoved: {
    label: 'Script removed',
    tone: 'danger',
    detail: 'The tracked script is no longer present in package.json.',
  },
  scriptUnreadable: {
    label: 'Script unreadable',
    tone: 'danger',
    detail: 'package.json could not be safely read or parsed.',
  },
  projectUnavailable: {
    label: 'Project unavailable',
    tone: 'danger',
    detail: 'The registered project folder is missing, changed, inaccessible, or could not be verified.',
  },
  cwdUnavailable: {
    label: 'Folder unavailable',
    tone: 'danger',
    detail: 'The configured working folder could not be verified beneath the project root.',
  },
  executableUnavailable: {
    label: 'Executable unavailable',
    tone: 'danger',
    detail: 'The approved executable could not be found or is no longer executable.',
  },
  needsReview: {
    label: 'Needs review',
    tone: 'warning',
    detail: 'Execution details or project verification identity changed since the last approval. Review and approve once to re-confirm this service.',
  },
};

export const manifestStatusText: Record<ManifestReadStatus, string> = {
  available: 'Scripts loaded from package.json.',
  missing: 'No package.json file in this project root. Enter a command manually.',
  malformed: 'package.json could not be parsed as valid JSON scripts.',
  tooLarge: 'package.json exceeds the 256 KiB read limit.',
  symlinkRejected: 'package.json is a symbolic link and was ignored for safety.',
  notRegularFile: 'package.json is not a regular file and was ignored for safety.',
  permissionDenied: 'Permission denied while reading package.json.',
  unreadable: 'package.json could not be read.',
};

const packageRunners = new Set(['bun', 'pnpm', 'yarn', 'npm']);

export function matchesTrackedScriptCommand(
  executable: string,
  args: readonly string[],
  scriptName: string,
): boolean {
  const trimmedExec = executable.trim();
  const slashIndex = trimmedExec.lastIndexOf('/');
  const basename = slashIndex >= 0 ? trimmedExec.slice(slashIndex + 1) : trimmedExec;
  return packageRunners.has(basename) && args.length === 2 && args[0] === 'run' && args[1] === scriptName;
}

export function isNameOnlyServiceEdit(
  existing: ServiceDefinition,
  draft: {
    name: string;
    executable: string;
    args: readonly string[];
    relativeCwd: string;
    healthUrl: string;
    trackedScriptName: string | null;
  },
): boolean {
  const normalizedCwd = draft.relativeCwd.trim() === '.' ? '' : draft.relativeCwd.trim();
  const normalizedHealth = draft.healthUrl.trim() || null;
  const manifestMatches =
    (draft.trackedScriptName === null && existing.manifestSource === null) ||
    (draft.trackedScriptName !== null &&
      existing.manifestSource === 'package.json' &&
      existing.manifestScriptName === draft.trackedScriptName);
  return (
    manifestMatches &&
    draft.executable.trim() === existing.executable &&
    draft.args.length === existing.args.length &&
    draft.args.every((arg, index) => arg === existing.args[index]) &&
    normalizedCwd === existing.relativeCwd &&
    normalizedHealth === existing.healthUrl
  );
}

export function formatCommandPreview(executable: string, args: readonly string[]): string {
  return [executable, ...args].join(' ');
}

export function formatServiceMutationFeedback(result: ServiceMutationResult): {
  feedback?: string;
  error?: string;
} {
  if (result.outcome === 'cancelled') {
    return { feedback: 'Approval cancelled. Storage was left unchanged.' };
  }
  if (result.outcome === 'changedDuringReview') {
    return {
      error:
        'Service settings or project files changed while the approval dialog was open. Review and try again.',
    };
  }
  return result.approvalGranted
    ? { feedback: 'Service definition approved and saved.' }
    : { feedback: 'Service name saved. Existing approval status was preserved.' };
}

export function hasTrackedSubdirectoryMismatch(
  trackedScriptName: string | null,
  relativeCwd: string,
): boolean {
  const normalized = relativeCwd.trim();
  return trackedScriptName !== null && normalized !== '' && normalized !== '.';
}
