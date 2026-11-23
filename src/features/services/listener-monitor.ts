import type { QueryClient, QueryKey } from '@tanstack/react-query';
import { AttentionPoll, type PollClock, pollClock } from '../../app/attention-poll';
import type { WindowAttention } from '../../app/window-attention';
import { getListenerProcesses, listListeners, type ListenerSnapshot, type ProcessSnapshot } from '../../ipc/listeners';
import { normalizeIpcError, type IpcError } from '../../ipc/settings';

export const listenerKey = ['services', 'listeners'] as const;
export const processKey = ['services', 'processes'] as const;

export type Feed<T> = {
  active: boolean;
  awaitingFresh: boolean;
  fetching: boolean;
  latest: T | null;
  lastUsable: T | null;
  failure: IpcError | null;
};

export const emptyFeed: Feed<never> = {
  active: false, awaitingFresh: false, fetching: false, latest: null, lastUsable: null, failure: null,
};

type PollOptions<T> = {
  key: QueryKey;
  interval: number;
  read: () => Promise<T>;
  usable: (result: T) => boolean;
};

class ListenerPoll<T extends { sampledAt: string }> {
  private readonly poll: AttentionPoll;

  constructor(
    private readonly client: QueryClient,
    private readonly options: PollOptions<T>,
    time: PollClock,
  ) {
    this.poll = new AttentionPoll({
      interval: options.interval,
      sample: (isCurrent) => this.sample(isCurrent),
      onAttention: (active) => this.update((state) => ({
        ...state, active, awaitingFresh: true, fetching: false,
      })),
      onStart: () => this.update((state) => ({ ...state, fetching: true })),
    }, time);
  }

  setActive(active: boolean) {
    this.poll.setActive(active);
  }

  setInterval(interval: number) {
    this.poll.setInterval(interval);
  }

  refresh = () => this.poll.refresh();

  private async sample(isCurrent: () => boolean) {
    try {
      const latest = await this.options.read();
      if (!isCurrent()) return false;
      const previous = this.client.getQueryData<Feed<T>>(this.options.key)?.latest;
      this.update((state) => ({
        ...state, latest, fetching: false, awaitingFresh: false, failure: null,
        lastUsable: this.options.usable(latest) ? latest : state.lastUsable,
      }));
      return previous?.sampledAt !== latest.sampledAt;
    } catch (error) {
      if (!isCurrent()) return false;
      this.update((state) => ({
        ...state,
        failure: normalizeIpcError(error, 'DevOS could not complete the listening ports read.'),
        fetching: false,
        awaitingFresh: false,
      }));
      return true;
    }
  }

  private update(reduce: (state: Feed<T>) => Feed<T>) {
    this.client.setQueryData<Feed<T>>(this.options.key, (state) => reduce(state ?? emptyFeed));
  }
}

export class ListenerMonitor {
  private readonly endpoints: ListenerPoll<ListenerSnapshot>;
  private readonly owners: ListenerPoll<ProcessSnapshot>;

  constructor(
    client: QueryClient,
    readers = { endpoints: listListeners, owners: getListenerProcesses },
    time = pollClock,
  ) {
    this.endpoints = new ListenerPoll(client, {
      key: listenerKey, interval: 2_000, read: readers.endpoints,
      usable: (snapshot) => snapshot.listeners.length > 0 || snapshot.tables.some(({ status }) => status === 'complete'),
    }, time);
    this.owners = new ListenerPoll(client, {
      key: processKey, interval: 10_000, read: readers.owners, usable: () => true,
    }, time);
  }

  setAttention = (mode: WindowAttention) => {
    if (mode !== 'hidden') this.endpoints.setInterval(mode === 'focused' ? 2_000 : 5_000);
    this.endpoints.setActive(mode !== 'hidden');
    this.owners.setActive(mode === 'focused');
  };

  refreshPorts = () => this.endpoints.refresh();
}
