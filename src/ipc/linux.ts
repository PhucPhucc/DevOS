import { invoke } from '@tauri-apps/api/core';
import { normalizeIpcError, type IpcError } from './settings';

export type LinuxInventoryIssue =
  | 'sourceMissing'
  | 'permissionDenied'
  | 'timedOut'
  | 'readFailed'
  | 'malformedData'
  | 'limitReached';

type Unavailable = { status: 'unavailable'; issue: LinuxInventoryIssue };

export type HostPlatform = 'linux' | 'windows';
export type WindowsFeatureState = 'enabled' | 'disabled' | 'unknown';
export type WslStatus = 'configured' | 'installed' | 'notInstalled';
export type WindowsEnvironment = {
  developerMode: WindowsFeatureState;
  longPaths: WindowsFeatureState;
  wslStatus: WslStatus;
};

export type OsInfo = {
  platform?: HostPlatform;
  sampledAt: string;
  distribution: { status: 'ready'; name: string; id: string | null; versionId: string | null } | Unavailable;
  kernelRelease: string | null;
  architecture: string | null;
  windowsEnvironment?: WindowsEnvironment;
};

export type InstalledPackage = {
  name: string;
  architecture: string | null;
  version: string | null;
  branch: string | null;
};

type NativePackageSource = 'rpm' | 'dpkg' | 'pacman';
export type WindowsPackageSource = 'winUser' | 'winSystem64' | 'winSystem32';
export type PackageSource = NativePackageSource | 'flatpakUser' | 'flatpakSystem' | WindowsPackageSource;
export type PackageReading = { status: 'ready'; packages: InstalledPackage[] } | Unavailable;
export type WindowsPackageSourceEntry = { source: WindowsPackageSource; reading: PackageReading };
export type PackageInventory = {
  sampledAt: string;
  native: { source: NativePackageSource; reading: PackageReading } | null;
  flatpakUser: PackageReading;
  flatpakSystem: PackageReading;
  windowsSources?: WindowsPackageSourceEntry[];
};

export type UnitScope = 'user' | 'system';
export type SystemdUnit = {
  name: string;
  runtime: { description: string; loadState: string; activeState: string; subState: string } | null;
  unitFileState: string | null;
};
export type UnitInventory = {
  sampledAt: string;
  units: SystemdUnit[];
  runtimeIssue: LinuxInventoryIssue | null;
  unitFilesIssue: LinuxInventoryIssue | null;
};

export type UserUnitAction = 'start' | 'stop' | 'restart';
export type UserUnitActionRequest = { unitName: string; action: UserUnitAction };
export type UserUnitActionResult =
  | { outcome: 'cancelled' | 'completed' }
  | { outcome: 'failed'; reason: string }
  | { outcome: 'unconfirmed'; queued: boolean };

export type DotfileTarget = 'niri' | 'foot';
export type DotfilePreview = {
  path: string;
  sha256: string;
  sizeBytes: number;
  content: string;
  redacted: boolean;
  truncated: boolean;
};
export type ConfigBackup = {
  id: string;
  target: DotfileTarget;
  originalPath: string;
  sha256: string;
  sizeBytes: number;
  createdAt: string;
};
export type CreateBackupResult = { outcome: 'created'; backup: ConfigBackup } | { outcome: 'cancelled' };
export type DotfileRestorePreview = {
  revision: string;
  current: DotfilePreview | null;
  backup: DotfilePreview;
  alreadyMatches: boolean;
};
export type RestoreBackupResult =
  | { outcome: 'cancelled' | 'unchanged' }
  | { outcome: 'restored'; sha256: string; safetyBackup: ConfigBackup | null }
  | { outcome: 'unverified'; recoveryPath: string | null; safetyBackup: ConfigBackup | null };

function ensureVisible(message: string) {
  if (typeof document !== 'undefined' && document.visibilityState !== 'visible') {
    throw { code: 'UNAVAILABLE', message, retryable: true } satisfies IpcError;
  }
}

export const linuxOsQueryKey = ['linux', 'os'] as const;

export async function getOsInfo(): Promise<OsInfo> {
  ensureVisible('Linux inventory is paused while the window is hidden.');
  try {
    return await invoke<OsInfo>('get_os_info', {});
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not read OS information.');
  }
}

export async function listPackages(): Promise<PackageInventory> {
  ensureVisible('Linux inventory is paused while the window is hidden.');
  try {
    return await invoke<PackageInventory>('list_packages', {});
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not read installed packages.');
  }
}

export async function listUnits(scope: UnitScope): Promise<UnitInventory> {
  ensureVisible('Linux inventory is paused while the window is hidden.');
  try {
    return await invoke<UnitInventory>('list_units', { scope });
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not read systemd units.');
  }
}

export async function userUnitAction(request: UserUnitActionRequest): Promise<UserUnitActionResult> {
  try {
    return await invoke<UserUnitActionResult>('user_unit_action', request);
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the user service action.');
  }
}

export async function previewDotfile(target: DotfileTarget): Promise<DotfilePreview> {
  ensureVisible('Dotfile access is paused while the window is hidden.');
  try {
    return await invoke<DotfilePreview>('preview_config_change', { target });
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not preview this configuration file.');
  }
}

export async function listConfigBackups(): Promise<ConfigBackup[]> {
  ensureVisible('Dotfile access is paused while the window is hidden.');
  try {
    return await invoke<ConfigBackup[]>('list_config_backups', {});
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not read backup history.');
  }
}

export async function createConfigBackup(target: DotfileTarget, expectedSha256: string): Promise<CreateBackupResult> {
  try {
    return await invoke<CreateBackupResult>('create_config_backup', { target, expectedSha256 });
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not create the backup.');
  }
}

export async function previewConfigRestore(backupId: string): Promise<DotfileRestorePreview> {
  ensureVisible('Dotfile access is paused while the window is hidden.');
  try {
    return await invoke<DotfileRestorePreview>('preview_config_restore', { backupId });
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not preview this restore.');
  }
}

export async function restoreConfigBackup(backupId: string, expectedRevision: string): Promise<RestoreBackupResult> {
  try {
    return await invoke<RestoreBackupResult>('restore_config_backup', { backupId, expectedRevision });
  } catch (error) {
    throw normalizeIpcError(error, 'DevOS could not complete the restore.');
  }
}
