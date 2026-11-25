import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import {
  getServiceRunLogs,
  listServiceRuns,
  type ServiceRunList,
  type ServiceRunLogs,
} from '../src/ipc/services';
import { normalizeIpcError, type IpcError } from '../src/ipc/settings';
import { getSystemSnapshot, type SystemSnapshot } from '../src/ipc/system';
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
      message: 'DevOS could not complete the service definition request.',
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
  };

  try {
    await expect(getSystemSnapshot()).rejects.toEqual({
      code: 'UNAVAILABLE',
      message: 'System monitoring paused.',
      retryable: true,
    });

    page.visibilityState = 'visible';
    mockIPC((cmd, payload) => {
      if (cmd === 'get_system_snapshot') {
        expect(payload).toEqual({});
        return fullSnapshot;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });

    const result = await getSystemSnapshot();
    expect(result).toEqual(fullSnapshot);
  } finally {
    clearMocks();
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else Reflect.deleteProperty(globalThis, 'document');
  }
});
