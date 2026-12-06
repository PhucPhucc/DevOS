import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import {
  containerAction,
  getContainerDetails,
  getContainerLogs,
  listContainers,
  type ContainerActionResult,
  type ContainerDetail,
  type ContainerInventorySnapshot,
  type ContainerLogs,
} from '../src/ipc/containers';
import {
  createConfigBackup,
  getOsInfo,
  listConfigBackups,
  listPackages,
  listUnits,
  previewConfigRestore,
  previewDotfile,
  restoreConfigBackup,
  userUnitAction,
  type ConfigBackup,
  type CreateBackupResult,
  type DotfilePreview,
  type DotfileRestorePreview,
  type OsInfo,
  type PackageInventory,
  type RestoreBackupResult,
  type UnitInventory,
  type UserUnitActionResult,
} from '../src/ipc/linux';
import {
  cancelProfile,
  createProfile,
  deleteProfile,
  getProfileRun,
  listProfiles,
  previewProfile,
  runProfile,
  updateProfile,
  type Profile,
  type ProfileList,
  type ProfilePreview,
  type ProfileRun,
} from '../src/ipc/profiles';
import {
  getListenerCounts,
  getListenerProcesses,
  listListeners,
  type ListenerCounts,
  type ListenerSnapshot,
  type ProcessSnapshot,
} from '../src/ipc/listeners';
import {
  approveServiceDefinition,
  createServiceDefinition,
  deleteServiceDefinition,
  forceStopService,
  getServiceRunLogs,
  listServiceDefinitions,
  listServiceRuns,
  startService,
  stopService,
  suggestProjectScripts,
  updateServiceDefinition,
  type CreateServiceInput,
  type ForceStopResult,
  type ProjectScripts,
  type ServiceDefinition,
  type ServiceDeleteResult,
  type ServiceMutationResult,
  type ServiceRun,
  type ServiceRunList,
  type ServiceRunLogs,
  type UpdateServiceInput,
} from '../src/ipc/services';
import {
  getCapabilities,
  getSettings,
  normalizeIpcError,
  updateSettings,
  type IpcError,
  type Settings,
  type SettingsCapability,
} from '../src/ipc/settings';
import {
  getSystemSnapshot,
  setSystemProcessesSelection,
  signalSystemProcess,
  type ProcessSignalResult,
  type SystemSnapshot,
} from '../src/ipc/system';
import {
  getGitStatus,
  listEditorApps,
  listProjects,
  openEditor,
  openSavedEditor,
  registerProject,
  removeProject,
  reverifyProject,
  type EditorApps,
  type GitStatus,
  type OpenEditorResult,
  type Project,
  type RegisterResult,
  type RemoveResult,
  type ReverifyResult,
} from '../src/ipc/workspace';
import fixture from './fixtures/ipc/settings.json';

test('known native errors retain their typed code and safe message', () => {
  const error: IpcError = normalizeIpcError(fixture.invalidInput);
  expect(error).toEqual({ ...fixture.invalidInput, code: 'INVALID_INPUT' });
});

test('transport reasons do not escape into frontend error messages', () => {
  const raw = 'internal framework failure with an app-data path';
  expect(normalizeIpcError(raw)).toEqual({
    code: 'INTERNAL',
    message: 'DevOS could not complete the settings request.',
    retryable: false,
  });
});

test('getServiceRunLogs passes top-level cursor arguments and normalizes IPC errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const received: { cmd: string; payload: unknown }[] = [];
  const sampleLogs: ServiceRunLogs = {
    serviceId: 's1',
    runId: '11111111-2222-4333-8444-555555555555',
    status: 'available',
    unavailableReason: null,
    entries: [
      {
        sequence: 3,
        timestamp: '2026-11-25T00:00:01.000Z',
        stream: 'stdout',
        text: 'Listening on http://127.0.0.1:5173',
        truncated: false,
        redacted: false,
      },
    ],
    firstRetainedSequence: 1,
    lastSequence: 3,
    hasMoreBefore: true,
    gapBeforeCursor: false,
    retainedBytes: 128,
    maxBytes: 1_048_576,
    droppedLines: 0,
    droppedBytes: 0,
    truncatedLines: 0,
    redactedCount: 0,
  };

  try {
    mockIPC((cmd, payload) => {
      received.push({ cmd, payload });
      if (cmd === 'get_service_run_logs') {
        const args = payload as Record<string, unknown>;
        if (args.runId === 'missing') {
          return Promise.reject({
            code: 'SERVICE_RUN_NOT_FOUND',
            message: 'Service run was not found.',
            retryable: false,
          });
        }
        if (args.runId === 'crash') {
          return Promise.reject('raw transport path /home/user/.local/share/secret');
        }
        return sampleLogs;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });

    const result = await getServiceRunLogs({
      runId: sampleLogs.runId,
      afterSequence: 2,
      limit: 500,
    });
    expect(result).toEqual(sampleLogs);
    expect(received[0]).toEqual({
      cmd: 'get_service_run_logs',
      payload: {
        runId: sampleLogs.runId,
        afterSequence: 2,
        limit: 500,
      },
    });

    await expect(getServiceRunLogs({ runId: 'missing' })).rejects.toEqual({
      code: 'SERVICE_RUN_NOT_FOUND',
      message: 'Service run was not found.',
      retryable: false,
    });

    await expect(getServiceRunLogs({ runId: 'crash' })).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not complete the service request.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('listServiceRuns preserves canonical ServiceRunHealth wire fields', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const sampleRuns: ServiceRunList = {
    supervisorAvailable: true,
    supervisorIssue: null,
    runs: [
      {
        runId: '11111111-2222-4333-8444-555555555555',
        serviceId: 's1',
        state: 'running',
        startedAt: '2026-11-25T02:00:00.000Z',
        endedAt: null,
        exitCode: null,
        signal: null,
        outcomeReason: null,
        forceStopAvailable: false,
        stopRetryAvailable: false,
        escapedDescendantsWarning: false,
        health: {
          status: 'healthy',
          checkedAt: '2026-11-25T02:00:02.000Z',
          lastHealthyAt: '2026-11-25T02:00:02.000Z',
          httpStatus: 200,
          latencyMs: 11,
          consecutiveFailures: 0,
          failureReason: null,
        },
      },
    ],
  };

  try {
    mockIPC((cmd, payload) => {
      if (cmd === 'list_service_runs') {
        expect(payload).toEqual({});
        return sampleRuns;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });

    const result = await listServiceRuns();
    expect(result).toEqual(sampleRuns);
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('getSystemSnapshot preserves expanded Phase 3e host telemetry wire fields and enforces visibility gate', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const page = { visibilityState: 'hidden' };
  Object.defineProperty(globalThis, 'document', { configurable: true, value: page });

  const fullSnapshot: SystemSnapshot = {
    sampledAt: '2026-11-25T03:00:00.000Z',
    cpu: { status: 'ready', usagePercent: 14.5, intervalMs: 2_000, issue: null },
    memory: {
      status: 'ready',
      totalBytes: 16 * 1024 ** 3,
      availableBytes: 10 * 1024 ** 3,
      usedBytes: 6 * 1024 ** 3,
      issue: null,
    },
    swap: {
      status: 'ready',
      totalBytes: 8 * 1024 ** 3,
      availableBytes: 7 * 1024 ** 3,
      usedBytes: 1 * 1024 ** 3,
      issue: null,
    },
    loadAverage: {
      status: 'ready',
      one: 0.92,
      five: 1.05,
      fifteen: 0.88,
      logicalCores: 16,
      issue: null,
    },
    storage: {
      status: 'ready',
      mounts: [
        {
          id: 'root',
          label: 'Root & Home',
          mountPoint: '/',
          filesystem: 'btrfs',
          sharedHome: true,
          totalBytes: 512 * 1024 ** 3,
          usedBytes: 128 * 1024 ** 3,
          availableBytes: 384 * 1024 ** 3,
        },
      ],
      issue: null,
    },
    diskIo: {
      status: 'ready',
      readBytesPerSec: 2 * 1024 ** 2,
      writeBytesPerSec: 512 * 1024,
      intervalMs: 2_000,
      deviceCount: 1,
      issue: null,
    },
    network: {
      status: 'ready',
      rxBytesPerSec: 1024 * 1024,
      txBytesPerSec: 128 * 1024,
      totalRxBytes: 400 * 1024 ** 2,
      totalTxBytes: 90 * 1024 ** 2,
      intervalMs: 2_000,
      interfaceCount: 1,
      interfaces: [{
        id: 'enp1s0:10', name: 'enp1s0', linkState: 'up', includedInTotal: true,
        status: 'ready', rxBytesPerSec: 1024 * 1024, txBytesPerSec: 128 * 1024,
        totalRxBytes: 400 * 1024 ** 2, totalTxBytes: 90 * 1024 ** 2, issue: null,
      }],
      issue: null,
    },
    thermals: {
      status: 'ready',
      sensors: [
        {
          id: 'coretemp:temp1',
          label: 'coretemp · Package id 0',
          celsius: 52.5,
          criticalCelsius: 100,
        },
      ],
      issue: null,
    },
    processes: {
      sampledAt: '2026-11-25T03:00:00.000Z',
      status: 'ready',
      processes: [
        {
          id: '4200:1000',
          pid: 4200,
          name: 'devos-worker',
          cpuStatus: 'ready',
          cpuPercent: 12.5,
          cpuIssue: null,
          memoryBytes: 64 * 1024 ** 2,
        },
      ],
      truncated: false,
      issue: null,
    },
  };

  try {
    await expect(getSystemSnapshot()).rejects.toEqual({
      code: 'UNAVAILABLE',
      message: 'System monitoring paused.',
      retryable: true,
    });

    page.visibilityState = 'visible';
    const seen: { cmd: string; payload: unknown }[] = [];
    mockIPC((cmd, payload) => {
      seen.push({ cmd, payload });
      if (cmd === 'get_system_snapshot') {
        expect(payload).toEqual({});
        return fullSnapshot;
      }
      if (cmd === 'set_system_monitoring') {
        return null;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });

    const result = await getSystemSnapshot();
    expect(result).toEqual(fullSnapshot);
    await setSystemProcessesSelection(true);
    await setSystemProcessesSelection(false);
    expect(seen.slice(1)).toEqual([
      { cmd: 'set_system_monitoring', payload: { processesSelected: true } },
      { cmd: 'set_system_monitoring', payload: { processesSelected: false } },
    ]);
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else Reflect.deleteProperty(globalThis, 'document');
  }
});

test('signalSystemProcess sends expected payloads, handles outcomes, and normalizes typed IPC errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const calls: { cmd: string; payload: unknown }[] = [];

  try {
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      if (cmd !== 'signal_system_process') {
        throw new Error(`Unexpected command: ${cmd}`);
      }
      const request = payload as { processId?: string; action?: string };
      if (request.processId === '4200:1000' && request.action === 'terminate') {
        return { outcome: 'sent' } satisfies ProcessSignalResult;
      }
      if (request.processId === '4200:1000' && request.action === 'kill') {
        return { outcome: 'cancelled' } satisfies ProcessSignalResult;
      }
      if (request.processId === '4201:2000' && request.action === 'terminate') {
        return { outcome: 'alreadyExited' } satisfies ProcessSignalResult;
      }
      throw new Error('Unexpected signalSystemProcess payload');
    });

    expect(await signalSystemProcess('4200:1000', 'terminate')).toEqual({ outcome: 'sent' });
    expect(await signalSystemProcess('4200:1000', 'kill')).toEqual({ outcome: 'cancelled' });
    expect(await signalSystemProcess('4201:2000', 'terminate')).toEqual({ outcome: 'alreadyExited' });
    expect(calls).toEqual([
      { cmd: 'signal_system_process', payload: { processId: '4200:1000', action: 'terminate' } },
      { cmd: 'signal_system_process', payload: { processId: '4200:1000', action: 'kill' } },
      { cmd: 'signal_system_process', payload: { processId: '4201:2000', action: 'terminate' } },
    ]);

    mockIPC((cmd, payload) => {
      if (cmd !== 'signal_system_process') {
        return Promise.reject('unexpected command');
      }
      const request = payload as { processId?: string; action?: string };
      if (request.processId === '1:1') {
        return Promise.reject({
          code: 'PERMISSION_DENIED',
          message: 'PID 1 (init/systemd) cannot be signaled.',
          retryable: false,
        });
      }
      if (request.processId === '4202:3000') {
        return Promise.reject({
          code: 'SERVICE_RUNNING',
          message: 'Process belongs to owned service "api" in project "web". Stop it from Services.',
          retryable: false,
        });
      }
      if (request.processId === 'bad-id') {
        return Promise.reject({
          code: 'INVALID_INPUT',
          message: 'Select a valid running process identity.',
          retryable: false,
        });
      }
      return Promise.reject('raw /proc/4200/stat error');
    });

    await expect(signalSystemProcess('1:1', 'terminate')).rejects.toEqual({
      code: 'PERMISSION_DENIED',
      message: 'PID 1 (init/systemd) cannot be signaled.',
      retryable: false,
    });
    await expect(signalSystemProcess('4202:3000', 'kill')).rejects.toEqual({
      code: 'SERVICE_RUNNING',
      message: 'Process belongs to owned service "api" in project "web". Stop it from Services.',
      retryable: false,
    });
    await expect(signalSystemProcess('bad-id', 'terminate')).rejects.toEqual({
      code: 'INVALID_INPUT',
      message: 'Select a valid running process identity.',
      retryable: false,
    });
    await expect(signalSystemProcess('4203:4000', 'kill')).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not signal the selected process.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('normalizeIpcError preserves all 36 declared ErrorCode variants and rejects malformed envelopes', () => {
  const allCodes: IpcError['code'][] = [
    'INVALID_INPUT',
    'PERMISSION_DENIED',
    'TIMEOUT',
    'UNAVAILABLE',
    'INTERNAL',
    'PROJECT_NOT_FOUND',
    'PROJECT_ROOT_MISSING',
    'PROJECT_ROOT_CHANGED',
    'UNSUPPORTED_PATH',
    'EDITOR_APP_UNAVAILABLE',
    'EDITOR_LAUNCH_FAILED',
    'SERVICE_NOT_FOUND',
    'SERVICE_NAME_CONFLICT',
    'EXECUTABLE_NOT_FOUND',
    'CWD_UNAVAILABLE',
    'INVALID_HEALTH_URL',
    'MANIFEST_UNAVAILABLE',
    'SERVICE_NOT_APPROVED',
    'SERVICE_ALREADY_RUNNING',
    'SERVICE_NOT_RUNNING',
    'SERVICE_RUN_NOT_FOUND',
    'SERVICE_RUNNING',
    'SERVICE_SPAWN_FAILED',
    'SERVICE_STOP_FAILED',
    'FORCE_STOP_NOT_READY',
    'PROFILE_NOT_FOUND',
    'PROFILE_NAME_CONFLICT',
    'PROFILE_CHANGED',
    'PROFILE_NOT_RUNNABLE',
    'PROFILE_BUSY',
    'PROFILE_RUN_NOT_FOUND',
    'PROFILE_TARGET_IN_USE',
    'DOCKER_DISABLED',
    'DOCKER_UNAVAILABLE',
    'CONTAINER_NOT_FOUND',
    'CONTAINER_ACTION_FAILED',
  ];

  for (const code of allCodes) {
    expect(normalizeIpcError({ code, message: `Safe ${code}`, retryable: true })).toEqual({
      code,
      message: `Safe ${code}`,
      retryable: true,
    });
  }

  for (const malformed of [
    null,
    undefined,
    new Error('fs path /home/user/.ssh/id_ed25519'),
    { code: 'UNKNOWN_CODE', message: 'nope', retryable: false },
    { code: 'INVALID_INPUT', message: 123, retryable: false },
    { code: 'INVALID_INPUT', message: 'missing retryable' },
    { code: 'INVALID_INPUT', message: 'bad retryable', retryable: 'yes' },
  ]) {
    expect(normalizeIpcError(malformed, 'Custom safe fallback.')).toEqual({
      code: 'INTERNAL',
      message: 'Custom safe fallback.',
      retryable: false,
    });
  }
});

test('settings IPC wrappers pass expected arguments and normalize errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const calls: { cmd: string; payload: unknown }[] = [];
  const sampleCapabilities: [SettingsCapability] = [
    { id: 'settingsStorage', status: 'available', reason: null },
  ];
  const sampleSettings: Settings = {
    motionPreference: 'reduced',
    dockerEnabled: false,
    monitoringMode: 'adaptive',
    monitoringIntervalMs: 2_000,
    updatedAt: '2026-11-25T04:00:00.000Z',
  };

  try {
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      if (cmd === 'get_capabilities') return sampleCapabilities;
      if (cmd === 'get_settings') return sampleSettings;
      if (cmd === 'update_settings') return sampleSettings;
      throw new Error(`Unexpected command: ${cmd}`);
    });

    expect(await getCapabilities()).toEqual(sampleCapabilities);
    expect(await getSettings()).toEqual(sampleSettings);
    expect(await updateSettings('reduced')).toEqual(sampleSettings);
    expect(await updateSettings({ dockerEnabled: true })).toEqual(sampleSettings);
    expect(calls).toEqual([
      { cmd: 'get_capabilities', payload: {} },
      { cmd: 'get_settings', payload: {} },
      { cmd: 'update_settings', payload: { motionPreference: 'reduced' } },
      { cmd: 'update_settings', payload: { dockerEnabled: true } },
    ]);

    mockIPC((cmd) => {
      if (cmd === 'get_settings') {
        return Promise.reject({
          code: 'PERMISSION_DENIED',
          message: 'Settings storage is read-only.',
          retryable: false,
        });
      }
      return Promise.reject('unexpected transport panic /run/user/1000');
    });

    await expect(getSettings()).rejects.toEqual({
      code: 'PERMISSION_DENIED',
      message: 'Settings storage is read-only.',
      retryable: false,
    });
    await expect(getCapabilities()).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not complete the settings request.',
      retryable: false,
    });
    await expect(updateSettings('system')).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not complete the settings request.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('workspace and editor IPC wrappers cover all 9 commands and normalize errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const calls: { cmd: string; payload: unknown }[] = [];

  const sampleProject: Project = {
    id: 'p1',
    canonicalPath: '/tmp/project',
    name: 'project',
    createdAt: '2026-11-25T00:00:00.000Z',
    rootState: 'available',
    canReverify: false,
    manifests: ['Cargo.toml'],
  };
  const registerResult: RegisterResult = { outcome: 'registered', project: sampleProject };
  const removeResult: RemoveResult = { outcome: 'removed' };
  const reverifyResult: ReverifyResult = { outcome: 'reverified', project: sampleProject };
  const gitResult: GitStatus = {
    sampledAt: '2026-11-25T05:00:00.000Z',
    state: 'available',
    branch: 'main',
    detached: false,
    unborn: false,
    ahead: 0,
    behind: 0,
    staged: 1,
    unstaged: 0,
    untracked: 0,
    conflicted: 0,
    excludedPaths: 0,
  };
  const editorApps: EditorApps = {
    apps: [{ id: 'code.desktop', name: 'VS Code', group: 'editors' }],
    savedAppId: 'code.desktop',
  };
  const openResult: OpenEditorResult = { outcome: 'requested' };

  try {
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      switch (cmd) {
        case 'list_projects':
          return { projects: [sampleProject] };
        case 'register_project':
          return registerResult;
        case 'remove_project':
          return removeResult;
        case 'reverify_project':
          return reverifyResult;
        case 'get_git_status':
          return gitResult;
        case 'list_editor_apps':
          return editorApps;
        case 'open_editor_once':
        case 'open_editor_and_remember':
        case 'open_saved_editor':
          return openResult;
        default:
          throw new Error(`Unexpected command: ${cmd}`);
      }
    });

    expect(await listProjects()).toEqual({ projects: [sampleProject] });
    expect(await registerProject()).toEqual(registerResult);
    expect(await removeProject('p1')).toEqual(removeResult);
    expect(await reverifyProject('p1')).toEqual(reverifyResult);
    expect(await getGitStatus('p1')).toEqual(gitResult);
    expect(await listEditorApps('p1')).toEqual(editorApps);
    expect(await openEditor('p1', 'code.desktop', false)).toEqual(openResult);
    expect(await openEditor('p1', 'code.desktop', true)).toEqual(openResult);
    expect(await openSavedEditor('p1')).toEqual(openResult);

    expect(calls).toEqual([
      { cmd: 'list_projects', payload: {} },
      { cmd: 'register_project', payload: {} },
      { cmd: 'remove_project', payload: { projectId: 'p1' } },
      { cmd: 'reverify_project', payload: { projectId: 'p1' } },
      { cmd: 'get_git_status', payload: { projectId: 'p1' } },
      { cmd: 'list_editor_apps', payload: { projectId: 'p1' } },
      { cmd: 'open_editor_once', payload: { projectId: 'p1', appId: 'code.desktop' } },
      { cmd: 'open_editor_and_remember', payload: { projectId: 'p1', appId: 'code.desktop' } },
      { cmd: 'open_saved_editor', payload: { projectId: 'p1' } },
    ]);

    mockIPC((cmd) => {
      if (cmd === 'remove_project') {
        return Promise.reject({
          code: 'SERVICE_RUNNING',
          message: 'Stop active project services before removing this project.',
          retryable: false,
        });
      }
      return Promise.reject('raw ipc failure /home/user/secret');
    });

    await expect(removeProject('p1')).rejects.toEqual({
      code: 'SERVICE_RUNNING',
      message: 'Stop active project services before removing this project.',
      retryable: false,
    });
    await expect(getGitStatus('p1')).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not complete the workspace request.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('listeners IPC wrappers cover all 3 commands and normalize errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const calls: { cmd: string; payload: unknown }[] = [];

  const counts: ListenerCounts = {
    sampledAt: '2026-11-25T05:00:00.000Z',
    tables: [{ source: 'tcp4', status: 'complete', observedCount: 1 }],
    issues: [],
  };
  const snapshot: ListenerSnapshot = {
    ...counts,
    listeners: [
      {
        id: 'tcp4:10:127.0.0.1:5173',
        inode: '10',
        protocol: 'tcp',
        addressFamily: 'ipv4',
        localAddress: '127.0.0.1',
        localPort: 5173,
        isWildcard: false,
        ownerUid: 1000,
        ownerScope: 'mine',
        ownerIssue: null,
        socketIdentityIssue: null,
      },
    ],
  };
  const processes: ProcessSnapshot = {
    sampledAt: '2026-11-25T05:00:01.000Z',
    processes: [
      {
        id: 'tcp4:10:127.0.0.1:5173',
        pid: 4242,
        processName: 'vite',
        issue: null,
        projectId: 'p1',
        projectMatchReason: null,
      },
    ],
    issues: [],
  };

  try {
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      if (cmd === 'list_listeners') return snapshot;
      if (cmd === 'get_listener_counts') return counts;
      if (cmd === 'get_listener_processes') return processes;
      throw new Error(`Unexpected command: ${cmd}`);
    });

    expect(await listListeners()).toEqual(snapshot);
    expect(await getListenerCounts()).toEqual(counts);
    expect(await getListenerProcesses()).toEqual(processes);
    expect(calls).toEqual([
      { cmd: 'list_listeners', payload: {} },
      { cmd: 'get_listener_counts', payload: {} },
      { cmd: 'get_listener_processes', payload: {} },
    ]);

    mockIPC((cmd) => {
      if (cmd === 'get_listener_processes') {
        return Promise.reject({
          code: 'TIMEOUT',
          message: 'Process scan timed out.',
          retryable: true,
        });
      }
      return Promise.reject('procfs internal details');
    });

    await expect(getListenerProcesses()).rejects.toEqual({
      code: 'TIMEOUT',
      message: 'Process scan timed out.',
      retryable: true,
    });
    await expect(listListeners()).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not complete the listening ports read.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('services IPC wrappers cover all remaining definition and lifecycle commands and normalize errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const calls: { cmd: string; payload: unknown }[] = [];

  const definition: ServiceDefinition = {
    id: 's1',
    projectId: 'p1',
    projectName: 'project',
    name: 'Dev server',
    executable: 'bun',
    resolvedExecutable: '/usr/bin/bun',
    args: ['run', 'dev'],
    relativeCwd: '',
    verifiedCwd: '/tmp/project',
    healthUrl: 'http://127.0.0.1:5173',
    manifestSource: 'package.json',
    manifestScriptName: 'dev',
    approvedScriptPreview: 'vite',
    approvalStatus: 'approved',
    approvedAt: '2026-11-25T00:00:00.000Z',
    createdAt: '2026-11-25T00:00:00.000Z',
    updatedAt: '2026-11-25T00:00:00.000Z',
    scriptDrift: null,
    envPreview: { passedNames: ['HOME', 'PATH'], filteredCount: 2 },
  };
  const scripts: ProjectScripts = {
    projectId: 'p1',
    status: 'available',
    runner: 'bun',
    runnerSource: 'lockfile',
    truncated: false,
    suggestions: [],
  };
  const createInput: CreateServiceInput = {
    projectId: 'p1',
    name: 'Dev server',
    executable: 'bun',
    args: ['run', 'dev'],
    relativeCwd: '',
    healthUrl: 'http://127.0.0.1:5173',
    manifestSource: 'package.json',
    manifestScriptName: 'dev',
    convertedFromScript: null,
  };
  const updateInput: UpdateServiceInput = {
    serviceId: 's1',
    name: 'Web server',
    executable: 'bun',
    args: ['run', 'dev'],
    relativeCwd: '',
    healthUrl: 'http://127.0.0.1:5173',
    manifestSource: 'package.json',
    manifestScriptName: 'dev',
  };
  const mutationResult: ServiceMutationResult = {
    outcome: 'saved',
    definition,
    approvalGranted: true,
  };
  const deleteResult: ServiceDeleteResult = { outcome: 'deleted' };
  const sampleRun: ServiceRun = {
    runId: '11111111-2222-4333-8444-555555555555',
    serviceId: 's1',
    state: 'running',
    startedAt: '2026-11-25T05:00:00.000Z',
    endedAt: null,
    exitCode: null,
    signal: null,
    outcomeReason: null,
    forceStopAvailable: false,
    stopRetryAvailable: false,
    escapedDescendantsWarning: false,
    health: null,
  };
  const forceResult: ForceStopResult = {
    outcome: 'forced',
    run: { ...sampleRun, state: 'failed', signal: 'SIGKILL', outcomeReason: 'force_stopped' },
  };

  try {
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      switch (cmd) {
        case 'list_service_definitions':
          return { services: [definition] };
        case 'suggest_project_scripts':
          return scripts;
        case 'create_service_definition':
        case 'update_service_definition':
        case 'approve_service_definition':
          return mutationResult;
        case 'delete_service_definition':
          return deleteResult;
        case 'start_service':
        case 'stop_service':
          return sampleRun;
        case 'force_stop_service':
          return forceResult;
        default:
          throw new Error(`Unexpected command: ${cmd}`);
      }
    });

    expect(await listServiceDefinitions()).toEqual({ services: [definition] });
    expect(await suggestProjectScripts('p1')).toEqual(scripts);
    expect(await createServiceDefinition(createInput)).toEqual(mutationResult);
    expect(await updateServiceDefinition(updateInput)).toEqual(mutationResult);
    expect(await approveServiceDefinition('s1')).toEqual(mutationResult);
    expect(await deleteServiceDefinition('s1')).toEqual(deleteResult);
    expect(await startService('s1')).toEqual(sampleRun);
    expect(await stopService(sampleRun.runId)).toEqual(sampleRun);
    expect(await forceStopService(sampleRun.runId)).toEqual(forceResult);

    expect(calls).toEqual([
      { cmd: 'list_service_definitions', payload: {} },
      { cmd: 'suggest_project_scripts', payload: { projectId: 'p1' } },
      { cmd: 'create_service_definition', payload: createInput },
      { cmd: 'update_service_definition', payload: updateInput },
      { cmd: 'approve_service_definition', payload: { serviceId: 's1' } },
      { cmd: 'delete_service_definition', payload: { serviceId: 's1' } },
      { cmd: 'start_service', payload: { serviceId: 's1' } },
      { cmd: 'stop_service', payload: { runId: sampleRun.runId } },
      { cmd: 'force_stop_service', payload: { runId: sampleRun.runId } },
    ]);

    mockIPC((cmd) => {
      if (cmd === 'start_service') {
        return Promise.reject({
          code: 'SERVICE_NOT_APPROVED',
          message: 'Review and approve this service before starting.',
          retryable: false,
        });
      }
      if (cmd === 'force_stop_service') {
        return Promise.reject({
          code: 'FORCE_STOP_NOT_READY',
          message: 'Wait 5 seconds after Stop before sending SIGKILL.',
          retryable: true,
        });
      }
      return Promise.reject('raw tauri error');
    });

    await expect(startService('s1')).rejects.toEqual({
      code: 'SERVICE_NOT_APPROVED',
      message: 'Review and approve this service before starting.',
      retryable: false,
    });
    await expect(forceStopService(sampleRun.runId)).rejects.toEqual({
      code: 'FORCE_STOP_NOT_READY',
      message: 'Wait 5 seconds after Stop before sending SIGKILL.',
      retryable: true,
    });
    await expect(stopService(sampleRun.runId)).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not complete the service request.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
  }
});

test('containers IPC wrappers cover list_containers and get_container_details and enforce visibility gate', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const page = { visibilityState: 'hidden' };
  Object.defineProperty(globalThis, 'document', { configurable: true, value: page });

  const snapshot: ContainerInventorySnapshot = {
    sampledAt: '2026-11-26T00:00:00.000Z',
    adapterStatus: 'available',
    socketScope: 'system',
    engineVersion: '28.1.0',
    apiVersion: '1.47',
    containers: [],
    images: [],
    networks: [],
    volumes: [],
    issues: [],
  };
  const detail: ContainerDetail = {
    sampledAt: '2026-11-26T00:00:00.000Z',
    id: 'abcdef0123456789',
    shortId: 'abcdef012345',
    name: 'api',
    image: 'node:22',
    imageId: '111122223333',
    state: 'running',
    statusText: 'running',
    health: 'healthy',
    exitCode: 0,
    errorMessage: null,
    createdAt: '2026-11-26T00:00:00.000Z',
    startedAt: '2026-11-26T00:00:01.000Z',
    finishedAt: null,
    command: ['node', 'server.js'],
    workingDir: '/app',
    restartPolicy: 'unless-stopped',
    restartMaxRetries: 3,
    networkMode: 'bridge',
    ports: [],
    networks: [],
    mounts: [],
    envPreview: { visibleNames: ['PORT'], redactedCount: 1 },
    compose: null,
  };

  try {
    await expect(listContainers()).rejects.toEqual({
      code: 'UNAVAILABLE',
      message: 'Container monitoring paused.',
      retryable: true,
    });

    page.visibilityState = 'visible';
    mockIPC((cmd, payload) => {
      if (cmd === 'list_containers') {
        expect(payload).toEqual({});
        return snapshot;
      }
      if (cmd === 'get_container_details') {
        expect(payload).toEqual({ containerId: detail.id });
        return detail;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });

    expect(await listContainers()).toEqual(snapshot);
    expect(await getContainerDetails(detail.id)).toEqual(detail);

    const actionResult: ContainerActionResult = { outcome: 'completed', detail };
    mockIPC((cmd, payload) => {
      if (cmd === 'container_action') {
        expect(payload).toEqual({ containerId: detail.id, action: 'restart' });
        return actionResult;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });
    expect(await containerAction(detail.id, 'restart')).toEqual(actionResult);

    mockIPC(() =>
      Promise.reject({
        code: 'CONTAINER_NOT_FOUND',
        message: 'The requested container was not found.',
        retryable: false,
      }),
    );
    await expect(getContainerDetails('000000000000')).rejects.toEqual({
      code: 'CONTAINER_NOT_FOUND',
      message: 'The requested container was not found.',
      retryable: false,
    });
    await expect(containerAction('000000000000', 'stop')).rejects.toEqual({
      code: 'CONTAINER_NOT_FOUND',
      message: 'The requested container was not found.',
      retryable: false,
    });

    const sampleLogs: ContainerLogs = {
      containerId: detail.id,
      sessionId: 'clog-1',
      active: true,
      status: 'available',
      unavailableReason: null,
      streamError: null,
      entries: [
        {
          sequence: 1,
          timestamp: '2026-11-26T00:00:00Z',
          stream: 'stdout',
          text: 'ready on port 3000',
          truncated: false,
          redacted: false,
        },
      ],
      firstRetainedSequence: 1,
      lastSequence: 1,
      hasMoreBefore: false,
      gapBeforeCursor: false,
      retainedBytes: 18,
      maxBytes: 1_048_576,
      droppedLines: 0,
      droppedBytes: 0,
      truncatedLines: 0,
      redactedCount: 0,
    };
    mockIPC((cmd, payload) => {
      if (cmd === 'get_container_logs') {
        expect(payload).toEqual({
          containerId: detail.id,
          sessionId: 'clog-1',
          afterSequence: 1,
          limit: 300,
        });
        return sampleLogs;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });
    expect(
      await getContainerLogs({
        containerId: detail.id,
        sessionId: 'clog-1',
        afterSequence: 1,
        limit: 300,
      }),
    ).toEqual(sampleLogs);

    mockIPC(() =>
      Promise.reject({
        code: 'DOCKER_DISABLED',
        message: 'Docker integration is disabled in Settings.',
        retryable: false,
      }),
    );
    await expect(getContainerLogs({ containerId: detail.id })).rejects.toEqual({
      code: 'DOCKER_DISABLED',
      message: 'Docker integration is disabled in Settings.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else Reflect.deleteProperty(globalThis, 'document');
  }
});

test('linux and dotfile IPC wrappers cover all 9 commands, enforce visibility gate, and normalize errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const page = { visibilityState: 'hidden' };
  Object.defineProperty(globalThis, 'document', { configurable: true, value: page });

  const calls: { cmd: string; payload: unknown }[] = [];
  const sha = 'a'.repeat(64);
  const revision = 'b'.repeat(64);
  const osInfo: OsInfo = {
    sampledAt: '2026-11-29T09:00:00Z',
    distribution: { status: 'ready', name: 'Fedora Linux 44', id: 'fedora', versionId: '44' },
    kernelRelease: '7.3.4-200.fc44.x86_64',
    architecture: 'x86_64',
  };
  const packageInventory: PackageInventory = {
    sampledAt: '2026-11-29T09:00:00Z',
    native: { source: 'rpm', reading: { status: 'ready', packages: [{ name: 'bash', architecture: 'x86_64', version: '5.2', branch: null }] } },
    flatpakUser: { status: 'ready', packages: [] },
    flatpakSystem: { status: 'unavailable', issue: 'sourceMissing' },
  };
  const unitInventory: UnitInventory = {
    sampledAt: '2026-11-29T09:00:00Z',
    units: [{
      name: 'demo.service',
      runtime: { description: 'Demo', loadState: 'loaded', activeState: 'active', subState: 'running' },
      unitFileState: 'enabled',
    }],
    runtimeIssue: null,
    unitFilesIssue: null,
  };
  const actionResult: UserUnitActionResult = { outcome: 'completed' };
  const preview: DotfilePreview = {
    path: '/home/user/.config/niri/config.kdl',
    sha256: sha,
    sizeBytes: 12,
    content: '// config',
    redacted: false,
    truncated: false,
  };
  const backup: ConfigBackup = {
    id: 'b1',
    target: 'niri',
    originalPath: preview.path,
    sha256: sha,
    sizeBytes: 12,
    createdAt: '2026-11-29T09:00:00Z',
  };
  const createResult: CreateBackupResult = { outcome: 'created', backup };
  const restorePreview: DotfileRestorePreview = {
    revision,
    current: preview,
    backup: preview,
    alreadyMatches: true,
  };
  const restoreResult: RestoreBackupResult = {
    outcome: 'restored',
    sha256: sha,
    safetyBackup: backup,
  };

  try {
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      throw new Error(`Should not invoke ${cmd} while hidden`);
    });

    for (const run of [() => getOsInfo(), () => listPackages(), () => listUnits('user')]) {
      await expect(run()).rejects.toEqual({
        code: 'UNAVAILABLE',
        message: 'Linux inventory is paused while the window is hidden.',
        retryable: true,
      });
    }
    for (const run of [() => previewDotfile('niri'), () => listConfigBackups(), () => previewConfigRestore('b1')]) {
      await expect(run()).rejects.toEqual({
        code: 'UNAVAILABLE',
        message: 'Dotfile access is paused while the window is hidden.',
        retryable: true,
      });
    }
    expect(calls).toEqual([]);

    page.visibilityState = 'visible';
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      switch (cmd) {
        case 'get_os_info':
          return osInfo;
        case 'list_packages':
          return packageInventory;
        case 'list_units':
          return unitInventory;
        case 'user_unit_action':
          return actionResult;
        case 'preview_config_change':
          return preview;
        case 'list_config_backups':
          return [backup];
        case 'create_config_backup':
          return createResult;
        case 'preview_config_restore':
          return restorePreview;
        case 'restore_config_backup':
          return restoreResult;
        default:
          throw new Error(`Unexpected command: ${cmd}`);
      }
    });

    expect(await getOsInfo()).toEqual(osInfo);
    expect(await listPackages()).toEqual(packageInventory);
    expect(await listUnits('user')).toEqual(unitInventory);
    expect(await userUnitAction({ unitName: 'demo.service', action: 'restart' })).toEqual(actionResult);
    expect(await previewDotfile('niri')).toEqual(preview);
    expect(await listConfigBackups()).toEqual([backup]);
    expect(await createConfigBackup('niri', sha)).toEqual(createResult);
    expect(await previewConfigRestore('b1')).toEqual(restorePreview);
    expect(await restoreConfigBackup('b1', revision)).toEqual(restoreResult);

    expect(calls).toEqual([
      { cmd: 'get_os_info', payload: {} },
      { cmd: 'list_packages', payload: {} },
      { cmd: 'list_units', payload: { scope: 'user' } },
      { cmd: 'user_unit_action', payload: { unitName: 'demo.service', action: 'restart' } },
      { cmd: 'preview_config_change', payload: { target: 'niri' } },
      { cmd: 'list_config_backups', payload: {} },
      { cmd: 'create_config_backup', payload: { target: 'niri', expectedSha256: sha } },
      { cmd: 'preview_config_restore', payload: { backupId: 'b1' } },
      { cmd: 'restore_config_backup', payload: { backupId: 'b1', expectedRevision: revision } },
    ]);

    const windowsOsInfo: OsInfo = {
      platform: 'windows',
      sampledAt: '2026-12-06T09:00:00Z',
      distribution: { status: 'ready', name: 'Windows 11 Pro', id: 'Professional', versionId: '26H2' },
      kernelRelease: '10.0.26300.9974',
      architecture: 'x86_64',
      windowsEnvironment: { developerMode: 'enabled', longPaths: 'disabled', wslStatus: 'installed' },
    };
    const windowsPackages: PackageInventory = {
      sampledAt: '2026-12-06T09:00:00Z',
      native: null,
      flatpakUser: { status: 'unavailable', issue: 'sourceMissing' },
      flatpakSystem: { status: 'unavailable', issue: 'sourceMissing' },
      windowsSources: [
        { source: 'winUser', reading: { status: 'ready', packages: [{ name: 'Visual Studio Code', architecture: null, version: '1.99.0', branch: 'Microsoft Corporation' }] } },
        { source: 'winSystem64', reading: { status: 'ready', packages: [{ name: 'Git', architecture: 'x86_64', version: '2.49.0', branch: 'The Git Development Community' }] } },
        { source: 'winSystem32', reading: { status: 'ready', packages: [] } },
      ],
    };
    const windowsUnits: UnitInventory = {
      sampledAt: '2026-12-06T09:00:00Z',
      units: [{
        name: 'Spooler',
        runtime: { description: 'Print Spooler', loadState: 'own-process', activeState: 'running', subState: 'pid 4120' },
        unitFileState: 'automatic',
      }],
      runtimeIssue: null,
      unitFilesIssue: null,
    };
    mockIPC((cmd, payload) => {
      if (cmd === 'get_os_info') return windowsOsInfo;
      if (cmd === 'list_packages') return windowsPackages;
      if (cmd === 'list_units') {
        expect(payload).toEqual({ scope: 'system' });
        return windowsUnits;
      }
      if (cmd === 'user_unit_action') {
        return Promise.reject({
          code: 'UNAVAILABLE',
          message: 'Windows SCM services are read-only in DevOS. Manage project processes in Services.',
          retryable: false,
        });
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });
    expect(await getOsInfo()).toEqual(windowsOsInfo);
    expect(await listPackages()).toEqual(windowsPackages);
    expect(await listUnits('system')).toEqual(windowsUnits);
    await expect(userUnitAction({ unitName: 'demo.service', action: 'stop' })).rejects.toEqual({
      code: 'UNAVAILABLE',
      message: 'Windows SCM services are read-only in DevOS. Manage project processes in Services.',
      retryable: false,
    });

    mockIPC((cmd) => {
      if (cmd === 'preview_config_change') {
        return Promise.reject({
          code: 'PERMISSION_DENIED',
          message: 'DevOS could not verify safe ownership or access.',
          retryable: false,
        });
      }
      if (cmd === 'list_units') {
        return Promise.reject({
          code: 'TIMEOUT',
          message: 'Reading systemd units took too long.',
          retryable: true,
        });
      }
      return Promise.reject('raw dbus /run/user/1000 error');
    });

    await expect(previewDotfile('niri')).rejects.toEqual({
      code: 'PERMISSION_DENIED',
      message: 'DevOS could not verify safe ownership or access.',
      retryable: false,
    });
    await expect(listUnits('system')).rejects.toEqual({
      code: 'TIMEOUT',
      message: 'Reading systemd units took too long.',
      retryable: true,
    });

    mockIPC(() => Promise.reject('raw dbus /run/user/1000 error'));
    for (const [run, fallback] of [
      [() => getOsInfo(), 'DevOS could not read OS information.'],
      [() => listPackages(), 'DevOS could not read installed packages.'],
      [() => listUnits('user'), 'DevOS could not read systemd units.'],
      [() => userUnitAction({ unitName: 'demo.service', action: 'start' }), 'DevOS could not complete the user service action.'],
      [() => previewDotfile('foot'), 'DevOS could not preview this configuration file.'],
      [() => listConfigBackups(), 'DevOS could not read backup history.'],
      [() => createConfigBackup('foot', sha), 'DevOS could not create the backup.'],
      [() => previewConfigRestore('b1'), 'DevOS could not preview this restore.'],
      [() => restoreConfigBackup('b1', revision), 'DevOS could not complete the restore.'],
    ] as const) {
      await expect(run()).rejects.toEqual({
        code: 'INTERNAL',
        message: fallback,
        retryable: false,
      });
    }
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else Reflect.deleteProperty(globalThis, 'document');
  }
});

test('profiles IPC wrappers cover all 8 commands, enforce visibility gate, and normalize errors', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {} });
  const page = { visibilityState: 'hidden' };
  Object.defineProperty(globalThis, 'document', { configurable: true, value: page });

  const calls: { cmd: string; payload: unknown }[] = [];
  const token = 'c'.repeat(64);
  const profile: Profile = {
    id: 'p1',
    name: 'Morning',
    revision: 1,
    stepCount: 1,
    createdAt: '2026-11-30T10:00:00Z',
    updatedAt: '2026-11-30T10:00:00Z',
    steps: [{ id: 's1', position: 0, action: { kind: 'startUserUnit', unitName: 'demo.service' } }],
  };
  const listResult: ProfileList = {
    profiles: [profile],
    ownedServices: [{ id: 'svc1', label: 'API — /tmp/api' }],
    latestRun: null,
  };
  const previewResult: ProfilePreview = {
    profile,
    sampledAt: '2026-11-30T10:00:01Z',
    previewToken: token,
    steps: [{
      id: 's1',
      position: 0,
      target: 'demo.service',
      executable: null,
      cwd: null,
      argumentCount: null,
      state: 'ready',
    }],
  };
  const runResult: ProfileRun = {
    runId: 'r1',
    profileId: 'p1',
    state: 'running',
    profileName: 'Morning',
    revision: 1,
    startedAt: '2026-11-30T10:00:02Z',
    endedAt: null,
    cancelRequestedAt: null,
    steps: [{
      ...profile.steps[0],
      target: 'demo.service',
      state: 'running',
      startedAt: '2026-11-30T10:00:02Z',
      endedAt: null,
      reason: null,
      serviceRunId: null,
      queued: null,
    }],
  };

  try {
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      throw new Error(`Should not invoke ${cmd} while hidden`);
    });

    for (const run of [
      () => listProfiles(),
      () => createProfile({ name: 'Morning', steps: [] }),
      () => updateProfile({ profileId: 'p1', expectedRevision: 1, name: 'Morning', steps: [] }),
      () => deleteProfile({ profileId: 'p1', expectedRevision: 1 }),
      () => previewProfile('p1'),
      () => runProfile({ profileId: 'p1', expectedRevision: 1, previewToken: token }),
      () => getProfileRun('r1'),
      () => cancelProfile('r1'),
    ]) {
      await expect(run()).rejects.toEqual({
        code: 'UNAVAILABLE',
        message: 'Profile access is paused while the window is hidden.',
        retryable: true,
      });
    }
    expect(calls).toEqual([]);

    page.visibilityState = 'visible';
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload });
      switch (cmd) {
        case 'list_profiles':
          return listResult;
        case 'create_profile':
        case 'update_profile':
          return profile;
        case 'delete_profile':
          return { outcome: 'deleted' };
        case 'preview_profile':
          return previewResult;
        case 'run_profile':
          return { outcome: 'accepted', runId: 'r1' };
        case 'get_profile_run':
        case 'cancel_profile':
          return runResult;
        default:
          throw new Error(`Unexpected command: ${cmd}`);
      }
    });

    expect(await listProfiles()).toEqual(listResult);
    expect(await createProfile({ name: 'Morning', steps: [profile.steps[0].action] })).toEqual(profile);
    expect(await updateProfile({
      profileId: 'p1',
      expectedRevision: 1,
      name: 'Morning',
      steps: [profile.steps[0].action],
    })).toEqual(profile);
    expect(await deleteProfile({ profileId: 'p1', expectedRevision: 1 })).toEqual({ outcome: 'deleted' });
    expect(await previewProfile('p1')).toEqual(previewResult);
    expect(await runProfile({ profileId: 'p1', expectedRevision: 1, previewToken: token })).toEqual({
      outcome: 'accepted',
      runId: 'r1',
    });
    expect(await getProfileRun('r1')).toEqual(runResult);
    expect(await cancelProfile('r1')).toEqual(runResult);

    const windowsListResult: ProfileList = {
      profiles: [],
      ownedServices: [{ id: 'svc1', label: 'API — C:\\projects\\api' }],
      latestRun: null,
      userUnitsSupported: false,
    };
    const linuxListResult: ProfileList = {
      ...listResult,
      userUnitsSupported: true,
    };
    mockIPC((cmd) => {
      if (cmd === 'list_profiles') return windowsListResult;
      throw new Error(`Unexpected command: ${cmd}`);
    });
    expect(await listProfiles()).toEqual(windowsListResult);
    mockIPC((cmd) => {
      if (cmd === 'list_profiles') return linuxListResult;
      throw new Error(`Unexpected command: ${cmd}`);
    });
    expect(await listProfiles()).toEqual(linuxListResult);

    expect(calls).toEqual([
      { cmd: 'list_profiles', payload: {} },
      { cmd: 'create_profile', payload: { name: 'Morning', steps: [profile.steps[0].action] } },
      {
        cmd: 'update_profile',
        payload: { profileId: 'p1', expectedRevision: 1, name: 'Morning', steps: [profile.steps[0].action] },
      },
      { cmd: 'delete_profile', payload: { profileId: 'p1', expectedRevision: 1 } },
      { cmd: 'preview_profile', payload: { profileId: 'p1' } },
      { cmd: 'run_profile', payload: { profileId: 'p1', expectedRevision: 1, previewToken: token } },
      { cmd: 'get_profile_run', payload: { runId: 'r1' } },
      { cmd: 'cancel_profile', payload: { runId: 'r1' } },
    ]);

    mockIPC((cmd) => {
      if (cmd === 'run_profile') {
        return Promise.reject({
          code: 'PROFILE_CHANGED',
          message: 'The profile or one of its targets changed. Refresh the preview.',
          retryable: true,
        });
      }
      if (cmd === 'delete_profile') {
        return Promise.reject({
          code: 'PROFILE_TARGET_IN_USE',
          message: 'Remove references to this service from Profiles first.',
          retryable: false,
        });
      }
      return Promise.reject('raw sqlite /home/user/.local/share/devos/storage error');
    });

    await expect(runProfile({ profileId: 'p1', expectedRevision: 1, previewToken: token })).rejects.toEqual({
      code: 'PROFILE_CHANGED',
      message: 'The profile or one of its targets changed. Refresh the preview.',
      retryable: true,
    });
    await expect(deleteProfile({ profileId: 'p1', expectedRevision: 1 })).rejects.toEqual({
      code: 'PROFILE_TARGET_IN_USE',
      message: 'Remove references to this service from Profiles first.',
      retryable: false,
    });
    await expect(listProfiles()).rejects.toEqual({
      code: 'INTERNAL',
      message: 'DevOS could not complete the profile request.',
      retryable: false,
    });
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else Reflect.deleteProperty(globalThis, 'document');
  }
});
