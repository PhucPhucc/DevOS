import { useMutation, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { useEffect, useMemo, useRef, useState } from 'react';
import { AttentionPoll, type PollClock, pollClock } from '../../app/attention-poll';
import { ToolbarSlot } from '../../app/toolbar-context';
import { observeWindowAttention, type WindowAttention } from '../../app/window-attention';
import { DataTable, navigateTableRows, type DataColumn } from '../../components/ui/data-table';
import { EmptyState } from '../../components/ui/empty-state';
import { ErrorState } from '../../components/ui/error-state';
import { FilterBar } from '../../components/ui/filter-bar';
import { RefreshButton } from '../../components/ui/refresh-button';
import { InspectorPane, SplitPane } from '../../components/ui/split-pane';
import {
  cancelProfile, createProfile, deleteProfile, getProfileRun, listProfiles, previewProfile, runProfile,
  updateProfile, type Profile, type ProfileEdit, type ProfileList, type ProfilePreview, type ProfileRun,
  type ProfileRunSummary, type ProfileSummary,
} from '../../ipc/profiles';
import { normalizeIpcError, type IpcError } from '../../ipc/settings';
import { ProfileEditor, actionLabels } from './profile-editor';

export const profileListKey = ['profiles', 'list'] as const;
export const profilePreviewKey = (id: string | null) => ['profiles', 'preview', id] as const;
export const profileRunKey = (id: string | undefined) => ['profiles', 'run', id] as const;
const listKey = profileListKey;
const previewKey = profilePreviewKey;
const runKey = profileRunKey;
const queryDefaults = { retry: false, networkMode: 'always', refetchOnWindowFocus: false } as const;

const columns: DataColumn<ProfileSummary>[] = [
  { id: 'name', label: 'Profile', render: (profile) => profile.name },
  { id: 'steps', label: 'Steps', render: (profile) => <span className="tabular">{profile.stepCount}</span> },
];

const labels = {
  pending: 'Pending', running: 'Running', cancelling: 'Cancelling', succeeded: 'Succeeded',
  failed: 'Failed', unconfirmed: 'Unconfirmed', cancelled: 'Cancelled', skipped: 'Skipped',
} as const;

const reasonLabels: Record<string, string> = {
  cancelled: 'Cancellation requested.',
  priorStepFailed: 'An earlier step failed.',
  priorStepUnconfirmed: 'An earlier step could not be verified.',
  launchUnconfirmed: 'The service launch could not be verified. Check Services for its status.',
  jobUnconfirmed: 'The systemd job result could not be verified.',
  jobFailed: 'systemd reported a failed job.',
  SERVICE_NOT_FOUND: 'The saved DevOS service could not be found.',
  SERVICE_ALREADY_RUNNING: 'This DevOS service already has an active run.',
  SERVICE_NOT_APPROVED: 'Review the service approval in Services.',
  PROJECT_ROOT_CHANGED: 'The registered project folder changed.',
  PROJECT_ROOT_MISSING: 'The registered project folder is missing.',
  EXECUTABLE_NOT_FOUND: 'The approved executable is unavailable.',
  CWD_UNAVAILABLE: 'The approved working directory could not be verified.',
  INVALID_INPUT: 'The action is unsupported or the target is invalid.',
  PERMISSION_DENIED: 'Permission to access the target was denied.',
  TIMEOUT: 'Verifying the target took too long.',
  UNAVAILABLE: 'The target is missing, busy, or ineligible for this action.',
  PROFILE_CHANGED: 'The target changed after review.',
};

function reasonText(reason: string) {
  return reasonLabels[reason] ?? 'DevOS could not complete the step.';
}

export function StepPreview({ preview, owned, stale, userUnitsSupported = true }: {
  preview: ProfilePreview; owned: ProfileList['ownedServices']; stale: boolean; userUnitsSupported?: boolean;
}) {
  return <>
    <p className="profile-meta tabular">
      {stale ? 'Stale preview · ' : 'Previewed '}
      <time dateTime={preview.sampledAt}>{preview.sampledAt}</time>
    </p>
    {preview.steps.length === 0 && <p>Add a step before running this draft.</p>}
    <ol className="profile-steps">
      {preview.steps.map((entry, index) => {
        const { action } = preview.profile.steps[index];
        const target = entry.state === 'blocked' && 'serviceId' in action
          ? owned.find((item) => item.id === action.serviceId)?.label ?? entry.target : entry.target;
        const statusText = entry.state === 'ready'
          ? 'Ready'
          : !userUnitsSupported && 'unitName' in action && entry.code === 'UNAVAILABLE'
            ? 'systemd user services are only available on Linux.'
            : reasonText(entry.code);
        return <li key={entry.id}>
          <strong>{actionLabels[action.kind]}</strong>
          <div className="selectable">{target}</div>
          {entry.executable && <p className="profile-meta selectable">Executable {entry.executable}</p>}
          {entry.cwd && <p className="profile-meta selectable">Working directory {entry.cwd}</p>}
          {entry.argumentCount !== null && <p className="profile-meta tabular">{entry.argumentCount} approved arguments</p>}
          <p>{statusText}</p>
        </li>;
      })}
    </ol>
  </>;
}

export function RunDetails({ run, stale, userUnitsSupported = true }: {
  run: ProfileRun; stale: boolean; userUnitsSupported?: boolean;
}) {
  return <>
    <h2>{run.profileName}</h2>
    <p role="status">{labels[run.state]}{stale && ' · Last known status'}</p>
    <p className="profile-meta tabular">
      Revision {run.revision} · Started <time dateTime={run.startedAt}>{run.startedAt}</time>
    </p>
    {run.cancelRequestedAt && (
      <p className="profile-meta tabular">
        Cancellation requested <time dateTime={run.cancelRequestedAt}>{run.cancelRequestedAt}</time>
      </p>
    )}
    <ol className="profile-steps">
      {run.steps.map((step) => <li key={step.id}>
        <strong>{actionLabels[step.action.kind]}</strong>
        <div className="selectable">{step.target}</div>
        <p>{labels[step.state]}</p>
        {step.reason && <p className="profile-meta">{reasonText(step.reason)}</p>}
        {step.queued && <p className="profile-meta">{step.queued === 'yes' ? 'systemd accepted the job.' : 'Job acceptance is unknown.'}</p>}
        {step.serviceRunId && <p className="profile-meta selectable">Service run {step.serviceRunId}</p>}
      </li>)}
    </ol>
    {(run.state === 'failed' || run.state === 'unconfirmed' || run.state === 'cancelled') && (
      <p>
        {userUnitsSupported
          ? 'Earlier changes may still be in effect. Check Services or Linux for current state.'
          : 'Earlier changes may still be in effect. Check Services for current state.'}
      </p>
    )}
  </>;
}

export class ProfileRunMonitor {
  private readonly poll: AttentionPoll;
  private terminal = false;
  private failed = false;
  private currentAttention: WindowAttention = 'hidden';
  private summaryActive = false;
  private isInspecting = false;
  private oneShotInFlight: Promise<void> | null = null;

  constructor(
    private readonly client: QueryClient,
    private readonly runId: string,
    private readonly read: (runId: string) => Promise<ProfileRun> = getProfileRun,
    private readonly onFailure?: (error: IpcError | null) => void,
    time: PollClock = pollClock,
  ) {
    this.poll = new AttentionPoll(
      {
        interval: 1000,
        sample: (isCurrent) => this.sample(isCurrent),
        onAttention: () => {},
      },
      time,
    );
  }

  sync(attention: WindowAttention, activeInSummary: boolean, inspectRun: boolean) {
    this.currentAttention = attention;
    this.summaryActive = activeInSummary;
    this.isInspecting = inspectRun;
    if (attention !== 'hidden') {
      this.poll.setInterval(attention === 'focused' ? 1000 : 5000);
    }
    const cached = this.client.getQueryData<ProfileRun>(runKey(this.runId));
    if (cached && cached.state !== 'running' && cached.state !== 'cancelling') {
      this.terminal = true;
    }
    const activeRun = this.isRunActive(cached);
    const needsInitialTerminalRead = !this.terminal && !activeRun && inspectRun && !cached && !this.failed;
    this.poll.setActive(attention !== 'hidden' && (activeRun || needsInitialTerminalRead));
  }

  async refresh() {
    if (this.currentAttention === 'hidden') return;
    const cached = this.client.getQueryData<ProfileRun>(runKey(this.runId));
    if (this.isRunActive(cached)) {
      this.poll.setActive(true);
      await this.poll.refresh();
      return;
    }
    if (!this.isInspecting) return;
    if (this.oneShotInFlight) return this.oneShotInFlight;
    this.oneShotInFlight = this.sample(() => true).then(() => {
      this.oneShotInFlight = null;
    });
    return this.oneShotInFlight;
  }

  dispose() {
    this.poll.setActive(false);
  }

  private isRunActive(cached: ProfileRun | undefined) {
    if (this.terminal) return false;
    return cached ? cached.state === 'running' || cached.state === 'cancelling' : this.summaryActive;
  }

  private async sample(isCurrent: () => boolean) {
    try {
      const run = await this.read(this.runId);
      if (!isCurrent()) return false;
      this.client.setQueryData(runKey(this.runId), run);
      this.client.setQueryData<ProfileList>(listKey, (list) => (
        list && list.latestRun?.runId === run.runId
          ? { ...list, latestRun: { runId: run.runId, profileId: run.profileId, state: run.state } }
          : list
      ));
      this.failed = false;
      this.onFailure?.(null);
      if (run.state !== 'running' && run.state !== 'cancelling') {
        this.terminal = true;
        this.poll.setActive(false);
      }
      return true;
    } catch (error) {
      if (!isCurrent()) return false;
      const normalized = normalizeIpcError(error, 'DevOS could not read this profile run.');
      this.failed = true;
      this.onFailure?.(normalized);
      if (normalized.code === 'PROFILE_RUN_NOT_FOUND') {
        this.terminal = true;
        this.poll.setActive(false);
        void this.client.invalidateQueries({ queryKey: listKey });
      } else if (!this.isRunActive(this.client.getQueryData<ProfileRun>(runKey(this.runId)))) {
        this.poll.setActive(false);
      }
      return false;
    }
  }
}

function useRunResult(
  summary: ProfileRunSummary | null | undefined,
  attention: WindowAttention,
  inspectRun: boolean,
) {
  const client = useQueryClient();
  const [failure, setFailure] = useState<{ id: string; error: IpcError } | null>(null);
  const runId = summary?.runId;
  const result = useQuery<ProfileRun, IpcError>({
    ...queryDefaults,
    queryKey: runKey(runId),
    queryFn: () => getProfileRun(runId!),
    enabled: false,
  });
  const monitor = useMemo(() => {
    if (!runId) return null;
    return new ProfileRunMonitor(
      client,
      runId,
      getProfileRun,
      (error) => setFailure(error ? { id: runId, error } : null),
    );
  }, [client, runId]);
  useEffect(() => () => monitor?.dispose(), [monitor]);
  const summaryActive = summary?.state === 'running' || summary?.state === 'cancelling';
  useEffect(() => {
    monitor?.sync(attention, summaryActive, inspectRun);
  }, [attention, inspectRun, monitor, summaryActive]);
  const refresh = () => monitor?.refresh();
  return { data: result.data, error: runId && failure?.id === runId ? failure.error : undefined, refresh };
}

type Panel = { kind: 'profile'; id: string } | { kind: 'create' } | { kind: 'edit'; profile: Profile } | { kind: 'run' };

export function ProfilesPage() {
  const [attention, setAttention] = useState<WindowAttention>('hidden');
  useEffect(() => observeWindowAttention(setAttention), []);
  return <ProfilesScreen attention={attention} />;
}

export function ProfilesScreen({ attention, initialPanel = null }: {
  attention: WindowAttention;
  initialPanel?: Panel | null;
}) {
  const client = useQueryClient();
  const [filter, setFilter] = useState('');
  const [panel, setPanel] = useState<Panel | null>(initialPanel);
  const [lastSelected, setLastSelected] = useState('');
  const origin = useRef<HTMLElement | null>(null);
  const region = useRef<HTMLDivElement>(null);
  const visible = attention !== 'hidden';
  const profileId = panel?.kind === 'profile' ? panel.id : panel?.kind === 'edit' ? panel.profile.id : null;
  const profiles = useQuery<ProfileList, IpcError>({
    ...queryDefaults, queryKey: listKey, queryFn: listProfiles, enabled: visible,
  });
  const preview = useQuery<ProfilePreview, IpcError>({
    ...queryDefaults, queryKey: previewKey(profileId), queryFn: () => previewProfile(profileId!),
    enabled: visible && panel?.kind === 'profile',
  });
  const summary = profiles.data?.latestRun;
  const runId = summary?.runId;
  const run = useRunResult(summary, attention, panel?.kind === 'run');
  const observed = run.data ?? summary;
  const running = observed?.state === 'running' || observed?.state === 'cancelling';
  const [notice, setNotice] = useState<string | null>(null);

  const save = useMutation<Profile, IpcError, { edit: ProfileEdit; existing?: Profile }>({
    networkMode: 'always',
    mutationFn: ({ edit, existing }) => existing
      ? updateProfile({ profileId: existing.id, expectedRevision: existing.revision, ...edit }) : createProfile(edit),
    onSuccess: (saved) => {
      client.setQueryData<ProfileList>(listKey, (list) => list && ({
        ...list, profiles: [...list.profiles.filter((item) => item.id !== saved.id), saved]
          .sort((a, b) => a.name.localeCompare(b.name)),
      }));
      void client.invalidateQueries({ queryKey: listKey });
      void client.invalidateQueries({ queryKey: previewKey(saved.id) });
      setLastSelected(saved.id);
      setPanel({ kind: 'profile', id: saved.id });
    },
  });
  const remove = useMutation<{ outcome: 'deleted' | 'cancelled' }, IpcError, ProfileSummary>({
    networkMode: 'always',
    mutationFn: (profile) => deleteProfile({ profileId: profile.id, expectedRevision: profile.revision }),
    onSuccess: (result, profile) => {
      if (result.outcome === 'deleted') {
        client.setQueryData<ProfileList>(listKey, (list) => list && ({
          ...list, profiles: list.profiles.filter((item) => item.id !== profile.id),
        }));
        void client.invalidateQueries({ queryKey: listKey });
        closePanel();
      } else setNotice('Deletion cancelled.');
    },
  });
  const start = useMutation({
    networkMode: 'always',
    mutationFn: (data: ProfilePreview) => runProfile({
      profileId: data.profile.id, expectedRevision: data.profile.revision, previewToken: data.previewToken!,
    }),
    onSuccess: (result, data) => {
      if (result.outcome === 'cancelled') { setNotice('Run cancelled before any step started.'); return; }
      client.setQueryData<ProfileList>(listKey, (list) => list && ({
        ...list, latestRun: { runId: result.runId, profileId: data.profile.id, state: 'running' },
      }));
      setPanel({ kind: 'run' });
      void client.invalidateQueries({ queryKey: listKey });
    },
  });
  const cancel = useMutation({
    networkMode: 'always', mutationFn: cancelProfile,
    onSuccess: (result) => {
      // Fetch a fresh snapshot through the monitor to avoid overwriting a later outcome.
      if (result.runId === runId) void run.refresh();
    },
  });

  const pending = save.isPending || remove.isPending || start.isPending || cancel.isPending;
  const failure = save.error ?? remove.error ?? start.error ?? cancel.error;
  const selected = profiles.data?.profiles.find((profile) => profile.id === profileId);
  const revisionMismatch = Boolean(preview.data && selected && selected.revision !== preview.data.profile.revision);
  const stale = preview.isError || profiles.isError || revisionMismatch;
  const deletable = selected && (!preview.data || selected.revision >= preview.data.profile.revision)
    ? selected
    : preview.data?.profile;
  const deleteBlockedByRevision = revisionMismatch && !preview.error;
  const matchingRun = running && observed?.profileId === profileId;
  const owned = profiles.data?.ownedServices ?? [];
  const userUnitsSupported = profiles.data?.userUnitsSupported ?? true;
  const rows = profiles.data?.profiles.filter(({ name }) => name.toLowerCase().includes(filter.toLowerCase())) ?? [];

  function resetMessages() {
    save.reset(); remove.reset(); start.reset(); cancel.reset();
    setNotice(null);
  }

  function openPanel(next: Panel) {
    if (pending) return;
    if (next.kind === 'profile') setLastSelected(next.id);
    if (next.kind !== 'edit' && document.activeElement instanceof HTMLElement) origin.current = document.activeElement;
    resetMessages();
    setPanel(next);
  }

  function closePanel() {
    setPanel(null);
    const trigger = origin.current;
    requestAnimationFrame(() => {
      if (trigger?.isConnected) trigger.focus();
      else region.current?.querySelector<HTMLElement>('input[data-view-search]')?.focus();
    });
  }

  return <>
    <ToolbarSlot title="Profiles">
      <RefreshButton aria-disabled={!visible || pending} onRefresh={() => Promise.all([
        profiles.refetch({ cancelRefetch: false }),
        panel?.kind === 'profile' ? preview.refetch({ cancelRefetch: false }) : undefined,
        run.refresh(),
      ])} />
    </ToolbarSlot>
    <div className="profile-workbench" ref={region} onKeyDown={(event) => {
      if (event.defaultPrevented) return;
      if (event.key === 'Escape' && panel && !pending) {
        event.preventDefault();
        closePanel();
      } else navigateTableRows(event);
    }}>
      <SplitPane inspector={panel && <InspectorPane label="profile details" onClose={pending ? undefined : closePanel}>
        {failure && <ErrorState message={(failure as IpcError).message} />}
        {notice && <p role="status">{notice}</p>}
        {(panel.kind === 'create' || panel.kind === 'edit') && <ProfileEditor
          key={panel.kind === 'edit' ? panel.profile.id : 'new'}
          profile={panel.kind === 'edit' ? panel.profile : null} owned={owned} access={visible}
          pending={save.isPending} userUnitsSupported={userUnitsSupported} onCancel={closePanel}
          onSave={(edit) => save.mutate({ edit, existing: panel.kind === 'edit' ? panel.profile : undefined })} />}
        {panel.kind === 'profile' && <>
          <h2>{selected?.name ?? preview.data?.profile.name ?? 'Profile'}</h2>
          {preview.isFetching && <p role="status">Checking steps…</p>}
          {preview.error && (
            <ErrorState message={preview.error.message}>
              <button className="button secondary-button" type="button"
                disabled={!visible || pending || preview.isFetching}
                onClick={() => { void preview.refetch({ cancelRefetch: false }); }}>
                Retry preview
              </button>
            </ErrorState>
          )}
          {preview.data && <StepPreview preview={preview.data} owned={owned} stale={!!stale} userUnitsSupported={userUnitsSupported} />}
          <div className="profile-actions">
            <button className="button primary-button" type="button"
              disabled={!visible || pending || running || !!stale || preview.isFetching || !preview.data?.previewToken}
              onClick={() => { if (preview.data?.previewToken) start.mutate(preview.data); }}>Run profile</button>
            <button className="button secondary-button" type="button"
              disabled={!visible || pending || matchingRun || preview.isFetching || !preview.data || revisionMismatch}
              onClick={() => { if (preview.data) openPanel({ kind: 'edit', profile: preview.data.profile }); }}>Edit</button>
            <button className="button secondary-button profile-delete-button" type="button"
              disabled={!visible || pending || matchingRun || preview.isFetching || !deletable || deleteBlockedByRevision}
              onClick={() => { if (deletable) remove.mutate(deletable); }}>Delete</button>
          </div>
        </>}
        {panel.kind === 'run' && <>
          {run.error && <ErrorState message={run.error.message} />}
          {run.data ? <RunDetails run={run.data} stale={!!run.error} userUnitsSupported={userUnitsSupported} /> :
            <p role="status">{runId ? 'Reading profile run…' : 'No run in this session.'}</p>}
          {running && runId && <button type="button" className="button secondary-button"
            disabled={!visible || cancel.isPending || observed?.state === 'cancelling'}
            onClick={() => cancel.mutate(runId)}>
            {cancel.isPending || observed?.state === 'cancelling' ? 'Cancelling…' : 'Cancel remaining steps'}
          </button>}
        </>}
      </InspectorPane>}>
        <FilterBar search={{ label: 'Search profiles', value: filter, onValueChange: setFilter }}
          trailing={<>
            <button className="button secondary-button" type="button" disabled={pending || !runId}
              onClick={() => openPanel({ kind: 'run' })}>
              {running ? 'Active run' : 'Latest run'}
            </button>
            <button className="button primary-button" type="button" disabled={!visible || pending || !profiles.data}
              onClick={() => openPanel({ kind: 'create' })}>New profile</button>
          </>} />
        {profiles.isPending && <p role="status">Reading profiles…</p>}
        {profiles.error && <ErrorState message={profiles.error.message} />}
        {profiles.data && (rows.length
          ? <DataTable label="Profiles" columns={columns} rows={rows} getRowId={(row) => row.id}
            selection={{ id: profileId ?? lastSelected, onSelect: (id) => openPanel({ kind: 'profile', id }) }} />
          : <EmptyState title={filter ? 'No matching profiles' : 'No profiles yet'} />)}
      </SplitPane>
    </div>
  </>;
}
