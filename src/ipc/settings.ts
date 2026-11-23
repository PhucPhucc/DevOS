import { invoke } from '@tauri-apps/api/core';

export type MotionPreference = 'system' | 'reduced';

export type Settings = {
  motionPreference: MotionPreference;
  updatedAt: string | null;
};

export type SettingsCapability = { id: 'settingsStorage' } & (
  | { status: 'available'; reason: null }
  | { status: 'denied'; reason: 'permissionDenied' }
  | { status: 'unavailable'; reason: 'initializing' | 'storageUnavailable' }
);

const errorCodes = [
  'INVALID_INPUT', 'PERMISSION_DENIED', 'TIMEOUT', 'UNAVAILABLE', 'INTERNAL',
  'PROJECT_NOT_FOUND', 'PROJECT_ROOT_MISSING', 'PROJECT_ROOT_CHANGED', 'UNSUPPORTED_PATH',
  'EDITOR_NOT_FOUND', 'EDITOR_INVALID', 'EDITOR_CHANGED', 'EDITOR_LAUNCH_FAILED',
  'EDITOR_WRITABLE', 'EDITOR_SET_ID', 'EDITOR_FILE_CAPABILITIES',
  'EDITOR_CAPABILITY_CHECK_FAILED', 'EDITOR_OBSERVATION_FAILED',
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
  update_settings: { args: { motionPreference: MotionPreference }; result: Settings };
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

export function updateSettings(motionPreference: MotionPreference) {
  return invokeSettings('update_settings', { motionPreference });
}
