import { useState, type FormEvent } from 'react';
import { ToolbarSlot } from '../../app/toolbar-context';
import { ErrorState } from '../../components/ui/error-state';
import { RefreshButton } from '../../components/ui/refresh-button';
import { StorageStatus } from '../../components/ui/storage-status';
import { monitoringIntervals, type MonitoringInterval, type MonitoringMode, type MotionPreference, type Settings } from '../../ipc/settings';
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
        <section className="preference-section" aria-labelledby="monitoring-heading">
          <h2 id="monitoring-heading">Monitoring</h2>
          {ready && settings.data ? <MonitoringForm confirmed={settings.data} /> : settings.error
            ? <ErrorState message={settings.error.message} />
            : <p className="muted">{ready ? 'Loading monitoring preferences…' : 'Monitoring preferences require settings storage.'}</p>}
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

function MonitoringForm({ confirmed }: { confirmed: Settings }) {
  const { save } = useSettingsStorage();
  const [mode, setMode] = useState<MonitoringMode | null>(null);
  const [interval, setInterval] = useState<MonitoringInterval | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const selectedMode = mode ?? confirmed.monitoringMode;
  const selectedInterval = interval ?? confirmed.monitoringIntervalMs;
  const changed = selectedMode !== confirmed.monitoringMode || selectedInterval !== confirmed.monitoringIntervalMs;

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!changed || save.isPending) return;
    setSaved(false);
    setError(null);
    save.mutate({ monitoringMode: selectedMode, monitoringIntervalMs: selectedInterval }, {
      onSuccess: () => setSaved(true),
      onError: (failure) => setError(failure.message),
      onSettled: () => { setMode(null); setInterval(null); },
    });
  }

  return (
    <form className="motion-preference" onSubmit={submit}>
      <fieldset className="monitoring-options" disabled={save.isPending}>
        <legend>System and Overview</legend>
        <label>Sampling mode
          <select className="button secondary-button" value={selectedMode} aria-describedby="monitoring-mode-help"
            onChange={(event) => {
              setError(null);
              setSaved(false);
              setMode(event.currentTarget.value === 'continuous' ? 'continuous' : 'adaptive');
            }}>
            <option value="adaptive">Adaptive</option>
            <option value="continuous">Continuous</option>
          </select>
        </label>
        <label>Sample interval
          <select className="button secondary-button" value={selectedInterval}
            onChange={(event) => {
              const next = Number(event.currentTarget.value);
              const selected = monitoringIntervals.find((ms) => ms === next);
              if (selected) {
                setError(null);
                setSaved(false);
                setInterval(selected);
              }
            }}>
            {monitoringIntervals.map((ms) => <option key={ms} value={ms}>{ms / 1_000} s</option>)}
          </select>
        </label>
      </fieldset>
      <p className="muted" id="monitoring-mode-help">{selectedMode === 'continuous'
        ? 'Keeps sampling while System or Overview is open, even when the window is unfocused or hidden.'
        : 'Slows to at least 5 s when unfocused and pauses when hidden.'}</p>
      <div className="motion-save">
        <button type="submit" className="button primary-button" disabled={!changed || save.isPending}>Save monitoring</button>
        {saved && <span role="status">Monitoring preferences saved.</span>}
      </div>
      {error && <ErrorState message={error} />}
    </form>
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
        Local Docker inventory over <code>/run/docker.sock</code> on Linux or <code>\\.\pipe\docker_engine</code> on Windows. DevOS uses your existing session permissions and never runs privileged commands.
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
