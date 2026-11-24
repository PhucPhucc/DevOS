import { expect, test } from 'bun:test';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import {
  getServiceRunLogs,
  listServiceRuns,
  type ServiceRunList,
  type ServiceRunLogs,
} from '../src/ipc/services';
import { normalizeIpcError, type IpcError } from '../src/ipc/settings';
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
