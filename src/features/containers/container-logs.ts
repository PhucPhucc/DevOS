import type { QueryClient } from '@tanstack/react-query';
import { AttentionPoll, type PollClock, pollClock } from '../../app/attention-poll';
import type { WindowAttention } from '../../app/window-attention';
import {
  getContainerLogs,
  type ContainerLogEntry,
  type ContainerLogUnavailableReason,
  type ContainerLogs,
  type GetContainerLogsInput,
} from '../../ipc/containers';
import { normalizeIpcError, type IpcError } from '../../ipc/settings';
import {
  DEFAULT_RENDERED_LOG_LINES,
  EARLIER_LOG_FETCH_LIMIT,
  MAX_CACHED_LOG_RUNS,
  MAX_CLIENT_LOG_ENTRIES,
  sliceRenderedLogWindow,
} from '../services/services-data';

export { DEFAULT_RENDERED_LOG_LINES, EARLIER_LOG_FETCH_LIMIT, MAX_CLIENT_LOG_ENTRIES, sliceRenderedLogWindow };

export const containerLogsPrefixKey = ['containers', 'logs'] as const;
export const containerLogsLruKey = ['containers', 'logsLru'] as const;
export const containerLogsStatusKey = ['containers', 'logsStatus'] as const;

export function containerLogsKey(containerId: string) {
  return ['containers', 'logs', containerId] as const;
}

export type ContainerLogsStatus = {
  active: boolean;
  fetching: boolean;
  loadingEarlier: boolean;
  failure: IpcError | null;
};

export const emptyContainerLogsStatus: ContainerLogsStatus = {
  active: false,
  fetching: false,
  loadingEarlier: false,
  failure: null,
};

export function formatContainerLogUnavailableMessage(
  reason: ContainerLogUnavailableReason | null,
  streamError?: string | null,
): string {
  if (streamError && streamError.trim().length > 0) {
    return streamError;
  }
  switch (reason) {
    case 'notFound':
      return 'Container no longer exists in Docker.';
    case 'permissionDenied':
      return 'Permission denied accessing the Docker socket for container logs.';
    case 'socketUnavailable':
      return 'Docker log stream became unavailable because the daemon socket disconnected.';
    case 'malformedStream':
      return 'Docker returned a malformed container log stream.';
    case 'daemonError':
    case null:
      return 'Container log buffer is currently unavailable.';
  }
}

function sortUniqueContainerEntries(entries: readonly ContainerLogEntry[]): ContainerLogEntry[] {
  const bySeq = new Map<number, ContainerLogEntry>();
  for (const entry of entries) {
    bySeq.set(entry.sequence, entry);
  }
  return Array.from(bySeq.values()).sort((a, b) => a.sequence - b.sequence);
}

function computeHasMoreBefore(
  firstRetainedSequence: number | null,
  entries: readonly ContainerLogEntry[],
): boolean {
  if (firstRetainedSequence === null || entries.length === 0) return false;
  return entries[0].sequence > firstRetainedSequence;
}

export function mergeContainerLogs(
  previous: ContainerLogs | undefined,
  incoming: ContainerLogs,
  mode: 'tail' | 'before' = 'tail',
  options?: { paused?: boolean },
): ContainerLogs {
  const minRetained = incoming.firstRetainedSequence;
  if (
    !previous ||
    previous.status !== 'available' ||
    incoming.status !== 'available' ||
    previous.containerId !== incoming.containerId ||
    previous.sessionId !== incoming.sessionId
  ) {
    const sorted = sortUniqueContainerEntries(incoming.entries).filter(
      (entry) => minRetained === null || entry.sequence >= minRetained,
    );
    const bounded =
      sorted.length > MAX_CLIENT_LOG_ENTRIES
        ? sorted.slice(-MAX_CLIENT_LOG_ENTRIES)
        : sorted;
    return {
      ...incoming,
      entries: bounded,
      hasMoreBefore: computeHasMoreBefore(minRetained, bounded),
    };
  }

  if (mode === 'tail' && options?.paused) {
    const previousLastCachedSeq =
      previous.entries.length > 0 ? previous.entries[previous.entries.length - 1].sequence : 0;
    const previousSkippedTail =
      previous.entries.length > 0 && previous.lastSequence > previousLastCachedSeq;
    const nextLastSequence = Math.max(previous.lastSequence, incoming.lastSequence);

    if (
      previousSkippedTail ||
      previous.entries.length >= MAX_CLIENT_LOG_ENTRIES ||
      (incoming.gapBeforeCursor && previous.entries.length > 0)
    ) {
      return {
        ...incoming,
        entries: previous.entries,
        lastSequence: nextLastSequence,
        hasMoreBefore: computeHasMoreBefore(minRetained, previous.entries),
        gapBeforeCursor: previous.gapBeforeCursor || incoming.gapBeforeCursor,
      };
    }

    if (incoming.entries.length === 0 && !incoming.gapBeforeCursor) {
      return {
        ...incoming,
        entries: previous.entries,
        lastSequence: nextLastSequence,
        hasMoreBefore: computeHasMoreBefore(minRetained, previous.entries),
        gapBeforeCursor: previous.gapBeforeCursor,
      };
    }

    const combinedPaused = sortUniqueContainerEntries([...previous.entries, ...incoming.entries]);
    const boundedPaused =
      combinedPaused.length > MAX_CLIENT_LOG_ENTRIES
        ? combinedPaused.slice(0, MAX_CLIENT_LOG_ENTRIES)
        : combinedPaused;
    return {
      ...incoming,
      entries: boundedPaused,
      lastSequence: nextLastSequence,
      hasMoreBefore: computeHasMoreBefore(minRetained, boundedPaused),
      gapBeforeCursor: previous.gapBeforeCursor || incoming.gapBeforeCursor,
    };
  }

  if (
    mode === 'tail' &&
    incoming.entries.length === 0 &&
    incoming.firstRetainedSequence === previous.firstRetainedSequence &&
    !incoming.gapBeforeCursor
  ) {
    return {
      ...incoming,
      entries: previous.entries,
      hasMoreBefore: computeHasMoreBefore(minRetained, previous.entries),
      gapBeforeCursor: previous.gapBeforeCursor,
    };
  }

  const retainedPrevious =
    mode === 'tail' && incoming.gapBeforeCursor
      ? []
      : previous.entries.filter((entry) => minRetained === null || entry.sequence >= minRetained);

  const combined = sortUniqueContainerEntries(
    mode === 'before'
      ? [...incoming.entries, ...retainedPrevious]
      : [...retainedPrevious, ...incoming.entries],
  ).filter((entry) => minRetained === null || entry.sequence >= minRetained);

  const bounded =
    combined.length > MAX_CLIENT_LOG_ENTRIES
      ? combined.slice(-MAX_CLIENT_LOG_ENTRIES)
      : combined;

  return {
    ...incoming,
    entries: bounded,
    lastSequence: mode === 'before' ? previous.lastSequence : incoming.lastSequence,
    hasMoreBefore: computeHasMoreBefore(minRetained, bounded),
    gapBeforeCursor: mode === 'tail' ? incoming.gapBeforeCursor : previous.gapBeforeCursor,
  };
}

export function upsertContainerLogs(
  client: QueryClient,
  incoming: ContainerLogs,
  mode: 'tail' | 'before' = 'tail',
  options?: { paused?: boolean },
): ContainerLogs {
  const key = containerLogsKey(incoming.containerId);
  const previous = client.getQueryData<ContainerLogs>(key);
  const merged = mergeContainerLogs(previous, incoming, mode, options);
  client.setQueryData<ContainerLogs>(key, merged);

  const currentLru = client.getQueryData<string[]>(containerLogsLruKey) ?? [];
  const nextLru = [...currentLru.filter((id) => id !== incoming.containerId), incoming.containerId];
  while (nextLru.length > MAX_CACHED_LOG_RUNS) {
    const evictedId = nextLru.shift();
    if (evictedId) {
      client.removeQueries({ queryKey: containerLogsKey(evictedId), exact: true });
    }
  }
  client.setQueryData<string[]>(containerLogsLruKey, nextLru);
  return merged;
}

export function purgeAllContainerLogs(client: QueryClient) {
  client.removeQueries({ queryKey: containerLogsPrefixKey });
  client.removeQueries({ queryKey: containerLogsLruKey });
  client.removeQueries({ queryKey: containerLogsStatusKey });
}

export class ContainerLogsMonitor {
  private readonly poll: AttentionPoll;
  private attention: WindowAttention = 'focused';
  private containerId: string | null = null;
  private enabled = false;
  private paused = false;
  private loadingEarlier = false;
  private forceNextSample = false;

  constructor(
    private readonly client: QueryClient,
    private readonly readLogs: (input: GetContainerLogsInput) => Promise<ContainerLogs> = getContainerLogs,
    time: PollClock = pollClock,
  ) {
    this.poll = new AttentionPoll(
      {
        interval: 1_000,
        sample: (isCurrent) => this.sample(isCurrent),
        onAttention: (active) =>
          this.updateStatus((state) => ({
            ...state,
            active,
            fetching: false,
          })),
        onStart: () => this.updateStatus((state) => ({ ...state, fetching: true })),
      },
      time,
    );
  }

  setAttention = (mode: WindowAttention) => {
    this.attention = mode;
    this.syncPolling();
  };

  setTarget = ({
    containerId,
    enabled,
    paused = false,
  }: {
    containerId: string | null;
    enabled: boolean;
    paused?: boolean;
  }) => {
    const changedContainer = this.containerId !== containerId;
    this.containerId = containerId;
    this.enabled = enabled;
    this.paused = paused;
    if (changedContainer) {
      this.loadingEarlier = false;
      this.forceNextSample = Boolean(containerId && enabled);
      this.updateStatus((state) => ({
        ...state,
        loadingEarlier: false,
        failure: null,
      }));
      this.poll.setActive(false);
    }
    this.syncPolling();
  };

  setPaused = (paused: boolean) => {
    this.paused = paused;
  };

  refresh = () => {
    this.forceNextSample = true;
    this.syncPolling();
    return this.poll.refresh();
  };

  reset = () => {
    this.containerId = null;
    this.enabled = false;
    this.paused = false;
    this.loadingEarlier = false;
    this.forceNextSample = false;
    this.poll.setActive(false);
    purgeAllContainerLogs(this.client);
  };

  loadEarlier = async (): Promise<void> => {
    const containerId = this.containerId;
    if (!containerId || !this.enabled || this.loadingEarlier) return;
    const cached = this.client.getQueryData<ContainerLogs>(containerLogsKey(containerId));
    if (!cached || cached.status !== 'available' || cached.entries.length === 0) return;

    const firstLoadedSequence = cached.entries[0].sequence;
    const minRetained = cached.firstRetainedSequence ?? firstLoadedSequence;
    if (firstLoadedSequence <= minRetained) return;

    this.loadingEarlier = true;
    this.updateStatus((state) => ({ ...state, loadingEarlier: true, failure: null }));
    try {
      const page = await this.readLogs({
        containerId,
        sessionId: cached.sessionId,
        beforeSequence: firstLoadedSequence,
        limit: EARLIER_LOG_FETCH_LIMIT,
      });
      if (this.containerId !== containerId) return;
      upsertContainerLogs(this.client, page, 'before', { paused: false });
      this.updateStatus((state) => ({ ...state, loadingEarlier: false, failure: null }));
    } catch (error) {
      if (this.containerId !== containerId) return;
      this.updateStatus((state) => ({
        ...state,
        loadingEarlier: false,
        failure: normalizeIpcError(error, 'DevOS could not load earlier container logs.'),
      }));
    } finally {
      this.loadingEarlier = false;
    }
  };

  private syncPolling() {
    if (this.attention !== 'hidden') {
      this.poll.setInterval(this.attention === 'focused' ? 1_000 : 5_000);
    }
    const shouldPoll = Boolean(this.enabled && this.containerId && this.attention !== 'hidden');
    this.poll.setActive(shouldPoll);
  }

  private async sample(isCurrent: () => boolean): Promise<boolean> {
    if (this.loadingEarlier) return false;
    const containerId = this.containerId;
    if (!containerId || !this.enabled) return false;

    const cached = this.client.getQueryData<ContainerLogs>(containerLogsKey(containerId));
    if (cached && cached.status === 'available' && !cached.active && !this.forceNextSample) {
      this.updateStatus((state) => ({ ...state, fetching: false }));
      return false;
    }
    this.forceNextSample = false;

    const afterSequence =
      cached && cached.status === 'available' && cached.lastSequence > 0
        ? cached.lastSequence
        : undefined;

    try {
      const page = await this.readLogs({
        containerId,
        sessionId: cached?.sessionId,
        afterSequence,
        limit: DEFAULT_RENDERED_LOG_LINES,
      });
      if (!isCurrent() || this.containerId !== containerId || !this.enabled) return false;
      const merged = upsertContainerLogs(this.client, page, 'tail', { paused: this.paused });
      this.updateStatus((state) => ({
        ...state,
        fetching: false,
        failure: null,
      }));
      return merged.entries.length > (cached?.entries.length ?? 0) || merged.lastSequence !== (cached?.lastSequence ?? 0);
    } catch (error) {
      if (!isCurrent() || this.containerId !== containerId) return false;
      this.updateStatus((state) => ({
        ...state,
        fetching: false,
        failure: normalizeIpcError(error, 'DevOS could not load container logs.'),
      }));
      return true;
    }
  }

  private updateStatus(reduce: (state: ContainerLogsStatus) => ContainerLogsStatus) {
    this.client.setQueryData<ContainerLogsStatus>(containerLogsStatusKey, (state) =>
      reduce(state ?? emptyContainerLogsStatus),
    );
  }
}
