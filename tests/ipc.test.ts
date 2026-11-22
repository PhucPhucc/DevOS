import { expect, test } from 'bun:test';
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
