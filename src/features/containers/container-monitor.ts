import type { QueryClient } from '@tanstack/react-query';
import { AttentionPoll, type PollClock, pollClock } from '../../app/attention-poll';
import type { WindowAttention } from '../../app/window-attention';
import { listContainers, type ContainerInventorySnapshot } from '../../ipc/containers';
import { normalizeIpcError, type IpcError } from '../../ipc/settings';

export const containerInventoryKey = ['containers', 'inventory'] as const;

export type ContainerFeed = {
  active: boolean;
  awaitingFresh: boolean;
  fetching: boolean;
  latest: ContainerInventorySnapshot | null;
  lastUsable: ContainerInventorySnapshot | null;
  failure: IpcError | null;
};

export const emptyContainerFeed: ContainerFeed = {
  active: false,
  awaitingFresh: false,
  fetching: false,
  latest: null,
  lastUsable: null,
  failure: null,
};

export class ContainerMonitor {
  private readonly poll: AttentionPoll;

  constructor(
    private readonly client: QueryClient,
    private readonly read: () => Promise<ContainerInventorySnapshot> = listContainers,
    time: PollClock = pollClock,
  ) {
    this.poll = new AttentionPoll(
      {
        interval: 2_000,
        sample: (isCurrent) => this.sample(isCurrent),
        onAttention: (active) =>
          this.update((state) => ({
            ...state,
            active,
            awaitingFresh: active,
            fetching: false,
          })),
        onStart: () => this.update((state) => ({ ...state, fetching: true })),
      },
      time,
    );
  }

  setAttention = (mode: WindowAttention) => {
    if (mode !== 'hidden') {
      this.poll.setInterval(mode === 'focused' ? 2_000 : 5_000);
    }
    this.poll.setActive(mode !== 'hidden');
  };

  refresh = () => this.poll.refresh();

  reset = () => {
    this.poll.setActive(false);
    this.client.setQueryData<ContainerFeed>(containerInventoryKey, emptyContainerFeed);
  };

  private async sample(isCurrent: () => boolean) {
    try {
      const latest = await this.read();
      if (!isCurrent()) return false;
      const previous = this.client.getQueryData<ContainerFeed>(containerInventoryKey)?.latest;
      this.update((state) => ({
        ...state,
        latest,
        fetching: false,
        awaitingFresh: false,
        failure: null,
        lastUsable:
          latest.adapterStatus === 'available'
            ? latest
            : latest.adapterStatus === 'disabled'
              ? null
              : state.lastUsable,
      }));
      return previous?.sampledAt !== latest.sampledAt;
    } catch (error) {
      if (!isCurrent()) return false;
      this.update((state) => ({
        ...state,
        failure: normalizeIpcError(error, 'DevOS could not complete the container inventory read.'),
        fetching: false,
        awaitingFresh: false,
      }));
      return true;
    }
  }

  private update(reduce: (state: ContainerFeed) => ContainerFeed) {
    this.client.setQueryData<ContainerFeed>(containerInventoryKey, (state) =>
      reduce(state ?? emptyContainerFeed),
    );
  }
}
