import { invoke } from '@tauri-apps/api/core';

export type MotionPreference = 'system' | 'reduced';
export type MonitoringMode = 'adaptive' | 'continuous';
export const monitoringIntervals = [1_000, 2_000, 5_000, 10_000] as const;
export type MonitoringInterval = (typeof monitoringIntervals)[number];

export type Settings = {
  motionPreference: MotionPreference;
  dockerEnabled: boolean;
  monitoringMode: MonitoringMode;
  monitoringIntervalMs: MonitoringInterval;
  updatedAt: string | null;
};

export type SettingsPatch = Partial<Omit<Settings, 'updatedAt'>>;

export type SettingsCapability = { id: 'settingsStorage' } & (
  | { status: 'available'; reason: null }
  | { status: 'denied'; reason: 'permissionDenied' }
  | { status: 'unavailable'; reason: 'initializing' | 'storageUnavailable' }
);

const errorCodes = [
  'INVALID_INPUT', 'PERMISSION_DENIED', 'TIMEOUT', 'UNAVAILABLE', 'INTERNAL',
  'PROJECT_NOT_FOUND', 'PROJECT_ROOT_MISSING', 'PROJECT_ROOT_CHANGED', 'UNSUPPORTED_PATH',
  'EDITOR_APP_UNAVAILABLE', 'EDITOR_LAUNCH_FAILED',
  'SERVICE_NOT_FOUND', 'SERVICE_NAME_CONFLICT', 'EXECUTABLE_NOT_FOUND',
  'CWD_UNAVAILABLE', 'INVALID_HEALTH_URL', 'MANIFEST_UNAVAILABLE',
  'SERVICE_NOT_APPROVED', 'SERVICE_ALREADY_RUNNING', 'SERVICE_NOT_RUNNING',
  'SERVICE_RUN_NOT_FOUND', 'SERVICE_RUNNING', 'SERVICE_SPAWN_FAILED',
  'SERVICE_STOP_FAILED', 'FORCE_STOP_NOT_READY',
  'PROFILE_NOT_FOUND', 'PROFILE_NAME_CONFLICT', 'PROFILE_CHANGED', 'PROFILE_NOT_RUNNABLE',
  'PROFILE_BUSY', 'PROFILE_RUN_NOT_FOUND', 'PROFILE_TARGET_IN_USE',
  'DOCKER_DISABLED', 'DOCKER_UNAVAILABLE', 'CONTAINER_NOT_FOUND', 'CONTAINER_ACTION_FAILED',
] as const;

export type IpcError = {
  code: (typeof errorCodes)[number];
  message: string;
  retryable: boolean;
};

export function normalizeIpcError(error: unknown, fallback = 'DevOS could not complete the settings request.'): IpcError {
  if (
    typeof error === 'object' && error !== null &&
    'code' in error && 'message' in error && typeof error.message === 'string' &&
    'retryable' in error && typeof error.retryable === 'boolean'
  ) {
    const code = errorCodes.find((candidate) => candidate === error.code);
    if (code) return { code, message: error.message, retryable: error.retryable };
  }

  return { code: 'INTERNAL', message: fallback, retryable: false };
}

type Commands = {
  get_capabilities: { args: Record<string, never>; result: [SettingsCapability] };
  get_settings: { args: Record<string, never>; result: Settings };
  update_settings: { args: SettingsPatch; result: Settings };
};

async function invokeSettings<T extends keyof Commands>(command: T, args: Commands[T]['args']): Promise<Commands[T]['result']> {
  try {
    return await invoke<Commands[T]['result']>(command, args);
  } catch (error) {
    throw normalizeIpcError(error);
  }
}

export function getCapabilities() {
  return invokeSettings('get_capabilities', {});
}

export function getSettings() {
  return invokeSettings('get_settings', {});
}

export function updateSettings(patch: MotionPreference | SettingsPatch) {
  const args: SettingsPatch = typeof patch === 'string' ? { motionPreference: patch } : patch;
  return invokeSettings('update_settings', args);
}
