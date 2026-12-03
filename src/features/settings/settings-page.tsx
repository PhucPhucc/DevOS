import { useState, type FormEvent } from 'react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { ErrorState } from '../../components/ui/error-state';
import { RefreshButton } from '../../components/ui/refresh-button';
import { StorageStatus } from '../../components/ui/storage-status';
import type { MotionPreference, Settings } from '../../ipc/settings';
import { storageFeedback, useSettingsStorage } from './settings-storage';

const preferences = { system: 'System', reduced: 'Reduced' } satisfies Record<MotionPreference, string>;
const dockerModes = [
  { value: false, label: 'Disabled' },
  { value: true, label: 'Enabled' },
] as const;
const shortcuts = [
  ['Ctrl+K', 'Open commands'],
  ['Ctrl+1…8', 'Switch views in sidebar order'],
  ['/', 'Focus search in the current view'],
  ['Ctrl+R', 'Refresh the current view'],
  ['↑ / ↓', 'Move between commands, project rows, socket rows, container rows, unit rows, or profile rows'],
  ['Esc', 'Dismiss the open dialog or inspector'],
];

export function SettingsPage() {
  const { capability, ready, settings, refresh } = useSettingsStorage();
  const storage = storageFeedback(capability);
  const checking = capability.isFetching || settings.isFetching;

  return (
    <>
      <ToolbarSlot title="Settings">
        <RefreshButton disabled={checking} onRefresh={refresh} />
      </ToolbarSlot>
      <div className="preferences">
        <section className="preference-section" aria-labelledby="appearance-heading">
          <h2 id="appearance-heading">Appearance</h2>
          {ready && settings.data ? <MotionForm confirmed={settings.data} /> : settings.error
            ? <ErrorState message={settings.error.message} />
            : <p className="muted">{ready ? 'Loading motion preference…' : 'Motion preference requires settings storage.'}</p>}
        </section>
        <section className="preference-section" aria-labelledby="integrations-heading">
          <h2 id="integrations-heading">Integrations</h2>
          {ready && settings.data ? <DockerIntegrationForm confirmed={settings.data} /> : settings.error
            ? <ErrorState message={settings.error.message} />
            : <p className="muted">{ready ? 'Loading Docker integration preference…' : 'Integration preferences require settings storage.'}</p>}
        </section>
        <section className="preference-section" aria-labelledby="storage-heading">
          <h2 id="storage-heading">Storage</h2>
          <StorageStatus feedback={storage} />
        </section>
        <section className="preference-section" aria-labelledby="shortcuts-heading">
          <h2 id="shortcuts-heading">Shortcuts</h2>
          <dl className="shortcut-list">
            {shortcuts.map(([key, action]) => <div key={key}><dt><kbd>{key}</kbd></dt><dd>{action}</dd></div>)}
          </dl>
        </section>
      </div>
    </>
  );
}

function MotionForm({ confirmed }: { confirmed: Settings }) {
  const { save, settings } = useSettingsStorage();
  const [draft, setDraft] = useState<MotionPreference | null>(null);
  const [savedHere, setSavedHere] = useState(false);
  const [pendingHere, setPendingHere] = useState(false);
  const selected = draft ?? confirmed.motionPreference;

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (selected !== confirmed.motionPreference && !save.isPending) {
      setSavedHere(false);
      setPendingHere(true);
      save.mutate(
        { motionPreference: selected },
        {
          onSuccess: () => setSavedHere(true),
          onSettled: () => {
            setDraft(null);
            setPendingHere(false);
          },
        },
      );
    }
  }

  return (
    <form onSubmit={submit} className="motion-preference">
      <fieldset className="motion-options" disabled={save.isPending}>
        <legend>Motion preference</legend>
        <div className="segmented-control">
          {(Object.keys(preferences) as MotionPreference[]).map((preference) => (
            <label key={preference}>
              <input className="sr-only" type="radio" name="motionPreference"
                value={preference} checked={selected === preference}
                onChange={() => { save.reset(); setSavedHere(false); setDraft(preference); }} />
              <span>{preferences[preference]}</span>
            </label>
          ))}
        </div>
      </fieldset>
      <p className="muted">System follows the desktop preference. Reduced turns off interface motion.</p>
      {settings.isError && <ErrorState message={settings.error.message} />}
      {save.isError && pendingHere && <ErrorState message={'Could not save changes. ' + save.error.message} />}
      <div className="motion-save">
        <p className="saved-preference">Saved preference <strong>{preferences[confirmed.motionPreference]}</strong></p>
        <p className={savedHere && !pendingHere ? 'saved-note' : 'muted'} role="status">
          {pendingHere ? 'Saving changes…' : savedHere ? 'Changes saved.' : ''}
        </p>
        <button type="submit" className="button primary-button" disabled={selected === confirmed.motionPreference || save.isPending}>
          {pendingHere ? 'Saving…' : 'Save changes'}
        </button>
      </div>
    </form>
  );
}

function DockerIntegrationForm({ confirmed }: { confirmed: Settings }) {
  const { save } = useSettingsStorage();
  const [draft, setDraft] = useState<boolean | null>(null);
  const [savedHere, setSavedHere] = useState(false);
  const [pendingHere, setPendingHere] = useState(false);
  const selected = draft ?? confirmed.dockerEnabled;

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (selected !== confirmed.dockerEnabled && !save.isPending) {
      setSavedHere(false);
      setPendingHere(true);
      save.mutate(
        { dockerEnabled: selected },
        {
          onSuccess: () => setSavedHere(true),
          onSettled: () => {
            setDraft(null);
            setPendingHere(false);
          },
        },
      );
    }
  }

  return (
    <form onSubmit={submit} className="motion-preference">
      <fieldset className="motion-options" disabled={save.isPending}>
        <legend>Docker integration</legend>
        <div className="segmented-control">
          {dockerModes.map(({ value, label }) => (
            <label key={String(value)}>
              <input className="sr-only" type="radio" name="dockerEnabled"
                value={String(value)} checked={selected === value}
                onChange={() => { save.reset(); setSavedHere(false); setDraft(value); }} />
              <span>{label}</span>
            </label>
          ))}
        </div>
      </fieldset>
      <p className="muted">
        Read-only local Docker Unix socket inventory (<code>/run/docker.sock</code>). DevOS uses your existing socket permissions and never runs privileged commands.
      </p>
      {save.isError && pendingHere && <ErrorState message={'Could not save changes. ' + save.error.message} />}
      <div className="motion-save">
        <p className="saved-preference">Saved setting <strong>{confirmed.dockerEnabled ? 'Enabled' : 'Disabled'}</strong></p>
        <p className={savedHere && !pendingHere ? 'saved-note' : 'muted'} role="status">
          {pendingHere ? 'Saving changes…' : savedHere ? 'Changes saved.' : ''}
        </p>
        <button type="submit" className="button primary-button" disabled={selected === confirmed.dockerEnabled || save.isPending}>
          {pendingHere ? 'Saving…' : 'Save changes'}
        </button>
      </div>
    </form>
  );
}
