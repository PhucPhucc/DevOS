import { expect, test } from 'bun:test';
import { MutationObserver, QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { StorageStatus } from '../src/components/ui/storage-status';
import { SettingsPage } from '../src/features/settings/settings-page';
import { motionSaveOptions, settingsKey, SettingsProvider, storageFeedback } from '../src/features/settings/settings-storage';
import type { Settings } from '../src/ipc/settings';

test('storage readiness keeps startup, denied, and unavailable states distinct', () => {
  const initializing = storageFeedback({ isError: false, error: null, data: undefined });
  const denied = storageFeedback({ isError: false, error: null, data: [{ id: 'settingsStorage', status: 'denied', reason: 'permissionDenied' }] });
  const unavailable = storageFeedback({ isError: false, error: null, data: [{ id: 'settingsStorage', status: 'unavailable', reason: 'storageUnavailable' }] });
  const error = storageFeedback({ isError: true, error: new Error('Connection failed'), data: undefined });

  for (const feedback of [initializing, denied, unavailable, error]) {
    const markup = renderToStaticMarkup(<StorageStatus feedback={feedback} />);
    expect(markup).toContain('role="status"');
    expect(markup).toContain(feedback.title);
  }
  expect([initializing.status, denied.status, unavailable.status, error.status]).toEqual(['loading', 'denied', 'unavailable', 'error']);
});

test('a save updates the shared preference only after native confirmation', async () => {
  const client = new QueryClient();
  const original: Settings = {
    motionPreference: 'system', dockerEnabled: false, monitoringMode: 'adaptive', monitoringIntervalMs: 2_000, updatedAt: null,
  };
  const committed: Settings = { ...original, motionPreference: 'reduced', updatedAt: '2026-11-22T00:00:00.000Z' };
  const dockerCommitted: Settings = { ...committed, dockerEnabled: true, updatedAt: '2026-11-22T00:00:05.000Z' };
  client.setQueryData(settingsKey, original);
  client.setQueryData(['containers', 'inventory'], { stale: true });
  const denied = new Error('Save failed');
  const failedSave = new MutationObserver(client, {
    ...motionSaveOptions(client),
    mutationFn: () => Promise.reject(denied),
  });
  await expect(failedSave.mutate('reduced')).rejects.toBe(denied);
  expect(client.getQueryData<Settings>(settingsKey)).toEqual(original);

  let confirm!: (value: Settings) => void;
  const deferred = new Promise<Settings>((resolve) => { confirm = resolve; });
  const successfulSave = new MutationObserver(client, {
    ...motionSaveOptions(client),
    mutationFn: () => deferred,
  });
  const pending = successfulSave.mutate('reduced');
  expect(client.getQueryData<Settings>(settingsKey)).toEqual(original);
  confirm(committed);
  await expect(pending).resolves.toEqual(committed);
  expect(client.getQueryData<Settings>(settingsKey)).toEqual(committed);
  expect(client.getQueryData(['containers', 'inventory'])).toBeUndefined();

  const dockerSave = new MutationObserver(client, {
    ...motionSaveOptions(client),
    mutationFn: () => Promise.resolve(dockerCommitted),
  });
  await expect(dockerSave.mutate({ dockerEnabled: true })).resolves.toEqual(dockerCommitted);
  expect(client.getQueryData<Settings>(settingsKey)).toEqual(dockerCommitted);
  client.clear();
});

test('SettingsPage shortcuts list reflects all 8 primary views including Profiles', () => {
  const client = new QueryClient();
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <SettingsProvider>
        <SettingsPage />
      </SettingsProvider>
    </QueryClientProvider>,
  );
  expect(html).toContain('Ctrl+1…8');
  expect(html).not.toContain('Ctrl+1…7');
  expect(html).toContain('unit rows');
  expect(html).toContain('profile rows');
  client.clear();
});
