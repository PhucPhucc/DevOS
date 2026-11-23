import { useEffect, useState } from 'react';
import { queryOptions, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { AttentionPoll, type PollClock } from '../../app/attention-poll';
import { observeWindowAttention, type WindowAttention } from '../../app/window-attention';
import { getListenerCounts } from '../../ipc/listeners';

export const overviewListenerCounts = queryOptions({
  queryKey: ['overview', 'listener-counts'],
  async queryFn() {
    const counts = await getListenerCounts();
    if (!counts.tables.some((table) => table.status !== 'unavailable' && table.observedCount != null)) {
      throw new Error('Listener data unavailable.');
    }
    return counts;
  },
  networkMode: 'always',
  retry: false,
  refetchInterval: false,
  refetchOnWindowFocus: false,
  refetchOnReconnect: false,
});

export function createOverviewCountsPoll(client: QueryClient, clock?: PollClock) {
  const poll = new AttentionPoll({
    interval: 2_000,
    async sample() {
      const previous = client.getQueryData(overviewListenerCounts.queryKey);
      try {
        const counts = await client.fetchQuery(overviewListenerCounts);
        return previous?.sampledAt !== counts.sampledAt;
      } catch {
        // Query retains the last usable data and exposes the refresh error.
        return true;
      }
    },
    onAttention: () => {},
  }, clock);

  return {
    setAttention(mode: WindowAttention) {
      if (mode !== 'hidden') poll.setInterval(mode === 'focused' ? 2_000 : 5_000);
      poll.setActive(mode !== 'hidden');
    },
    refresh: poll.refresh,
  };
}

export function useOverviewListenerCounts() {
  const client = useQueryClient();
  const [poll] = useState(() => createOverviewCountsPoll(client));
  const { data, error } = useQuery({ ...overviewListenerCounts, enabled: false });
  useEffect(() => observeWindowAttention(poll.setAttention), [poll]);
  return { data, error, refresh: poll.refresh };
}
