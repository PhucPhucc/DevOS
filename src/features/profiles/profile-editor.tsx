import { useId, useState } from 'react';
import { listUnits } from '../../ipc/linux';
import { useQuery } from '@tanstack/react-query';
import type { OwnedChoice, Profile, ProfileAction, ProfileEdit } from '../../ipc/profiles';

export const actionLabels = {
  startOwnedService: 'Start DevOS service',
  startUserUnit: 'Start systemd User service',
  stopUserUnit: 'Stop systemd User service',
  restartUserUnit: 'Restart systemd User service',
} satisfies Record<ProfileAction['kind'], string>;

export function validUserServiceName(raw: string): boolean {
  const name = raw.trim();
  if (name.length > 255 || !name.endsWith('.service')) return false;
  const stem = name.slice(0, -'.service'.length);
  if (!stem || stem.endsWith('@') || !/^[A-Za-z0-9:_.\-@\\]+$/.test(stem)) return false;
  const at = stem.indexOf('@');
  return at === -1 || stem.indexOf('@', at + 1) === -1;
}

export function normalizeProfileEdit(name: string, steps: readonly ProfileAction[]): ProfileEdit {
  return {
    name: name.trim(),
    steps: steps.map((action) => ('unitName' in action ? { ...action, unitName: action.unitName.trim() } : action)),
  };
}

type DraftStep = { key: number; action: ProfileAction };

function replaceKind(kind: ProfileAction['kind'], current: ProfileAction): ProfileAction {
  return kind === 'startOwnedService'
    ? { kind, serviceId: '' }
    : { kind, unitName: 'unitName' in current ? current.unitName : '' };
}

export function ProfileEditor({ profile, owned, access, pending, userUnitsSupported = true, onSave, onCancel }: {
  profile: Profile | null; owned: OwnedChoice[]; access: boolean; pending: boolean;
  userUnitsSupported?: boolean;
  onSave: (definition: ProfileEdit) => void; onCancel: () => void;
}) {
  const [name, setName] = useState(profile?.name ?? '');
  const [draft, setDraft] = useState<DraftStep[]>(() =>
    (profile?.steps ?? []).map((step, key) => ({ key, action: step.action })));
  const [sequence, setSequence] = useState(draft.length);
  const suggestionsId = useId();
  const hasUnit = draft.some(({ action }) => 'unitName' in action);
  const units = useQuery({
    queryKey: ['profiles', 'userUnits'], queryFn: () => listUnits('user'),
    enabled: access && userUnitsSupported && hasUnit, retry: false, networkMode: 'always',
  });
  const disabled = pending || !access;
  const targets = draft.map(({ action }) => ('serviceId' in action ? action.serviceId : action.unitName.trim()));
  const duplicate = new Set(targets.filter(Boolean)).size !== targets.filter(Boolean).length;
  const invalidUnit = draft.some(
    ({ action }) => 'unitName' in action && action.unitName.trim() !== '' && !validUserServiceName(action.unitName),
  );
  const unsupportedUnit = !userUnitsSupported && hasUnit;

  function setAction(index: number, action: ProfileAction) {
    setDraft((steps) => steps.map((step, at) => at === index ? { ...step, action } : step));
  }

  function move(index: number, direction: number) {
    setDraft((steps) => {
      const next = [...steps];
      const [step] = next.splice(index, 1);
      next.splice(index + direction, 0, step);
      return next;
    });
  }

  return <form className="profile-form" onSubmit={(event) => {
    event.preventDefault();
    if (disabled || duplicate || invalidUnit || unsupportedUnit || targets.some((target) => !target) || !name.trim()) return;
    onSave(normalizeProfileEdit(name, draft.map(({ action }) => action)));
  }}>
    <h2>{profile ? 'Edit profile' : 'New profile'}</h2>
    <label>Profile name <input value={name} onChange={(event) => setName(event.target.value)}
      required maxLength={120} disabled={disabled} /></label>
    <ol className="profile-steps">
      {draft.map(({ key, action }, index) => {
        const availableKinds: ProfileAction['kind'][] = userUnitsSupported
          ? (Object.keys(actionLabels) as ProfileAction['kind'][])
          : 'serviceId' in action
            ? ['startOwnedService']
            : ['startOwnedService', action.kind];
        return <li key={key}>
          <fieldset disabled={disabled}>
            <legend>Step {index + 1}</legend>
            <label>Action <select value={action.kind} onChange={(event) =>
              setAction(index, replaceKind(event.target.value as ProfileAction['kind'], action))}>
              {availableKinds.map((kind) => <option key={kind} value={kind}>{actionLabels[kind]}</option>)}
            </select></label>
            {'serviceId' in action
              ? <label>DevOS service <select required value={action.serviceId} onChange={(event) =>
                setAction(index, { ...action, serviceId: event.target.value })}>
                <option value="">Select a service</option>
                {action.serviceId && !owned.some((service) => service.id === action.serviceId) &&
                  <option value={action.serviceId}>{action.serviceId}</option>}
                {owned.map(({ id, label }) => <option key={id} value={id}>{label}</option>)}
              </select></label>
              : <label>Exact User service name <input required list={suggestionsId} value={action.unitName} maxLength={255}
                placeholder="example.service" onChange={(event) => setAction(index, { ...action, unitName: event.target.value })} /></label>}
            <div className="profile-actions">
              <button className="button secondary-button" type="button" aria-label={`Move step ${index + 1} up`}
                disabled={index === 0} onClick={() => move(index, -1)}>Move up</button>
              <button className="button secondary-button" type="button" aria-label={`Move step ${index + 1} down`}
                disabled={index + 1 === draft.length} onClick={() => move(index, 1)}>Move down</button>
              <button className="button secondary-button" type="button" aria-label={`Remove step ${index + 1}`}
                onClick={() => setDraft((steps) => steps.filter((step) => step.key !== key))}>Remove</button>
            </div>
          </fieldset>
        </li>;
      })}
    </ol>
    <datalist id={suggestionsId}>{units.data?.units.filter((unit) => unit.name.endsWith('.service') && !unit.name.endsWith('@.service'))
      .map((unit) => <option key={unit.name} value={unit.name} />)}</datalist>
    {userUnitsSupported && hasUnit && units.isError && <p role="status">User service suggestions are unavailable. You can enter an exact name.</p>}
    {unsupportedUnit && (
      <p role="alert">systemd user service steps are only available on Linux. Switch each user service step to a DevOS service or remove it before saving.</p>
    )}
    {duplicate && <p role="alert">Each target can appear only once in this profile.</p>}
    {invalidUnit && (
      <p role="alert">Enter an exact user service name ending in .service (not an uninstantiated @.service template).</p>
    )}
    <div className="profile-actions">
      <button className="button secondary-button" type="button" disabled={disabled || draft.length >= 12}
        onClick={() => {
          setDraft([...draft, { key: sequence, action: { kind: 'startOwnedService', serviceId: '' } }]);
          setSequence(sequence + 1);
        }}>Add step</button>
      <button className="button primary-button" type="submit" disabled={disabled || duplicate || invalidUnit || unsupportedUnit || targets.some((target) => !target)}>
        {pending ? 'Saving…' : 'Save profile'}
      </button>
      <button className="button secondary-button" type="button" disabled={pending} onClick={onCancel}>Cancel</button>
    </div>
  </form>;
}
