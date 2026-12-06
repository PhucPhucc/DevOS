import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError, type IpcError } from './settings';

export type ProfileAction =
  | { kind: 'startOwnedService'; serviceId: string }
  | { kind: 'startUserUnit' | 'stopUserUnit' | 'restartUserUnit'; unitName: string };
export type ProfileSummary = {
  id: string; name: string; revision: number; stepCount: number; createdAt: string; updatedAt: string;
};
export type ProfileStep = { id: string; position: number; action: ProfileAction };
export type Profile = ProfileSummary & { steps: ProfileStep[] };
export type OwnedChoice = { id: string; label: string };
export type ProfileRunSummary = {
  runId: string; profileId: string;
  state: 'running' | 'cancelling' | 'succeeded' | 'failed' | 'unconfirmed' | 'cancelled';
};
export type ProfileRunStep = ProfileStep & {
  target: string;
  state: 'pending' | 'running' | 'succeeded' | 'failed' | 'unconfirmed' | 'skipped';
  startedAt: string | null; endedAt: string | null;
  reason: IpcError['code'] | 'cancelled' | 'priorStepFailed' | 'priorStepUnconfirmed' |
    'launchUnconfirmed' | 'jobUnconfirmed' | 'jobFailed' | null;
  serviceRunId: string | null; queued: 'yes' | 'unknown' | null;
};
export type ProfileRun = ProfileRunSummary & {
  profileName: string; revision: number; startedAt: string; endedAt: string | null;
  cancelRequestedAt: string | null; steps: ProfileRunStep[];
};
export type ProfileList = {
  profiles: ProfileSummary[]; latestRun: ProfileRunSummary | null; ownedServices: OwnedChoice[];
  userUnitsSupported?: boolean;
};
export type ProfilePreviewStep = {
  id: string; position: number; target: string; executable: string | null;
  cwd: string | null; argumentCount: number | null;
} & ({ state: 'ready' } | { state: 'blocked'; code: IpcError['code'] });
export type ProfilePreview = {
  profile: Profile; sampledAt: string; steps: ProfilePreviewStep[]; previewToken: string | null;
};
export type ProfileEdit = { name: string; steps: ProfileAction[] };
type ExpectedProfile = { profileId: string; expectedRevision: number };

type Commands = {
  list_profiles: { args: Record<string, never>; result: ProfileList };
  create_profile: { args: ProfileEdit; result: Profile };
  update_profile: { args: ProfileEdit & ExpectedProfile; result: Profile };
  delete_profile: { args: ExpectedProfile; result: { outcome: 'deleted' | 'cancelled' } };
  preview_profile: { args: { profileId: string }; result: ProfilePreview };
  run_profile: {
    args: ExpectedProfile & { previewToken: string };
    result: { outcome: 'accepted'; runId: string } | { outcome: 'cancelled' };
  };
  get_profile_run: { args: { runId: string }; result: ProfileRun };
  cancel_profile: { args: { runId: string }; result: ProfileRun };
};

async function invokeProfile<K extends keyof Commands>(command: K, args: Commands[K]['args']): Promise<Commands[K]['result']> {
  if (typeof document !== 'undefined' && document.visibilityState !== 'visible') {
    throw { code: 'UNAVAILABLE', message: 'Profile access is paused while the window is hidden.', retryable: true } satisfies IpcError;
  }
  try {
    return await invoke<Commands[K]['result']>(command, args);
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the profile request.');
  }
}

export const listProfiles = () => invokeProfile('list_profiles', {});
export const createProfile = (input: ProfileEdit) => invokeProfile('create_profile', input);
export const updateProfile = (input: ProfileEdit & ExpectedProfile) => invokeProfile('update_profile', input);
export const deleteProfile = (input: ExpectedProfile) => invokeProfile('delete_profile', input);
export const previewProfile = (profileId: string) => invokeProfile('preview_profile', { profileId });
export const runProfile = (input: ExpectedProfile & { previewToken: string }) => invokeProfile('run_profile', input);
export const getProfileRun = (runId: string) => invokeProfile('get_profile_run', { runId });
export const cancelProfile = (runId: string) => invokeProfile('cancel_profile', { runId });
