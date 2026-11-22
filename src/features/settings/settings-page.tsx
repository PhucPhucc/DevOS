import { useState, type FormEvent } from 'react';
import { AlertCircle, SlidersHorizontal } from 'lucide-react';
import { StorageStatus } from '../../components/ui/storage-status';
import type { MotionPreference, Settings } from '../../ipc/settings';
import { storageFeedback, useSettingsStorage } from './settings-storage';

const preferences = {
  system: { label: 'System', detail: 'Follow the desktop’s reduced-motion preference.' },
  reduced: { label: 'Reduced', detail: 'Turn off interface animations and transitions.' },
} satisfies Record<MotionPreference, { label: string; detail: string }>;

export function SettingsPage() {
  const { capability, ready, settings, refresh } = useSettingsStorage();
  const storage = storageFeedback(capability);
  const canCheckAgain = settings.isError || (!ready && storage.status !== 'loading');

  return (
    <>
      <div className="page-heading">
        <div>
          <h1 tabIndex={-1}>Settings</h1>
          <p className="muted">Manage preferences for this device.</p>
        </div>
      </div>
      <section className="panel" aria-labelledby="appearance-heading">
        <div className="panel-heading">
          <span className="panel-icon"><SlidersHorizontal size={20} aria-hidden="true" /></span>
          <div>
            <h2 id="appearance-heading">Appearance</h2>
            <p className="muted">Control how DevOS animates.</p>
          </div>
        </div>
        {ready && settings.data ? <MotionForm confirmed={settings.data} /> : (
          <div className="panel-body settings-feedback">
            {!ready ? <StorageStatus feedback={storage} /> : settings.isError ? (
              <StorageStatus feedback={{ status: 'error', title: 'Could not load settings', detail: settings.error.message }} />
            ) : (
              <StorageStatus feedback={{ status: 'loading', title: 'Loading settings…', detail: 'Reading your saved preference.' }} />
            )}
            {canCheckAgain && (
              <button type="button" className="button secondary-button" disabled={capability.isFetching || settings.isFetching} onClick={() => void refresh()}>
                Check again
              </button>
            )}
          </div>
        )}
      </section>
    </>
  );
}

function MotionForm({ confirmed }: { confirmed: Settings }) {
  const { save, settings, refresh } = useSettingsStorage();
  const [draft, setDraft] = useState<MotionPreference | null>(null);
  const selected = draft ?? confirmed.motionPreference;

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (selected !== confirmed.motionPreference && !save.isPending) {
      save.mutate(selected, { onSettled: () => setDraft(null) });
    }
  }

  return (
    <form onSubmit={submit}>
      <div className="panel-body preference-body">
        {settings.isError && (
          <div className="settings-feedback read-error">
            <StorageStatus feedback={{ status: 'error', title: 'Could not refresh settings', detail: settings.error.message }} />
            <button type="button" className="button secondary-button" disabled={settings.isFetching || save.isPending} onClick={() => void refresh()}>
              Check again
            </button>
          </div>
        )}
        <fieldset className="preference-options" disabled={save.isPending}>
          <legend>Motion preference</legend>
          {(Object.keys(preferences) as MotionPreference[]).map((preference) => (
            <label className="preference-option" key={preference}>
              <input
                type="radio"
                name="motionPreference"
                value={preference}
                checked={selected === preference}
                onChange={() => { save.reset(); setDraft(preference); }}
                aria-describedby={`motion-${preference}-description`}
              />
              <span>
                <strong>{preferences[preference].label}</strong>
                <span className="muted option-description" id={`motion-${preference}-description`}>{preferences[preference].detail}</span>
              </span>
            </label>
          ))}
        </fieldset>
        {save.isError && (
          <div className="error-message" role="alert">
            <AlertCircle size={18} aria-hidden="true" />
            <div><strong>Could not save changes</strong><p>{save.error.message}</p></div>
          </div>
        )}
      </div>
      <footer className="panel-footer setting-footer">
        <div className="saved-preference">
          <p>Saved preference <strong>{preferences[confirmed.motionPreference].label}</strong></p>
          <p className={save.isSuccess ? 'saved-note' : 'muted'} role="status">
            {save.isPending ? 'Saving changes…' : save.isSuccess ? 'Changes saved.' : ''}
          </p>
        </div>
        <button type="submit" className="button primary-button" disabled={selected === confirmed.motionPreference || save.isPending}>
          {save.isPending ? 'Saving…' : 'Save changes'}
        </button>
      </footer>
    </form>
  );
}
