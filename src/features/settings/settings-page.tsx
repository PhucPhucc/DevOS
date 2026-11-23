import { useState, type FormEvent } from 'react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { ErrorState } from '../../components/ui/error-state';
import { RefreshButton } from '../../components/ui/refresh-button';
import { StorageStatus } from '../../components/ui/storage-status';
import type { MotionPreference, Settings } from '../../ipc/settings';
import { storageFeedback, useSettingsStorage } from './settings-storage';

const preferences = { system: 'System', reduced: 'Reduced' } satisfies Record<MotionPreference, string>;
const shortcuts = [
  ['Ctrl+K', 'Open commands'],
  ['Ctrl+1…5', 'Switch views in sidebar order'],
  ['/', 'Focus search in the current view'],
  ['Ctrl+R', 'Refresh the current view'],
  ['↑ / ↓', 'Move between commands, project rows, or socket rows'],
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
  const selected = draft ?? confirmed.motionPreference;

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (selected !== confirmed.motionPreference && !save.isPending) {
      save.mutate(selected, { onSettled: () => setDraft(null) });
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
                onChange={() => { save.reset(); setDraft(preference); }} />
              <span>{preferences[preference]}</span>
            </label>
          ))}
        </div>
      </fieldset>
      <p className="muted">System follows the desktop preference. Reduced turns off interface motion.</p>
      {settings.isError && <ErrorState message={settings.error.message} />}
      {save.isError && <ErrorState message={'Could not save changes. ' + save.error.message} />}
      <div className="motion-save">
        <p className="saved-preference">Saved preference <strong>{preferences[confirmed.motionPreference]}</strong></p>
        <p className={save.isSuccess ? 'saved-note' : 'muted'} role="status">
          {save.isPending ? 'Saving changes…' : save.isSuccess ? 'Changes saved.' : ''}
        </p>
        <button type="submit" className="button primary-button" disabled={selected === confirmed.motionPreference || save.isPending}>
          {save.isPending ? 'Saving…' : 'Save changes'}
        </button>
      </div>
    </form>
  );
}
