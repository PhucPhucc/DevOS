import { createContext, useContext, useEffect, useState, type ReactNode } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { observeWindowAttention, type WindowAttention } from '../../app/window-attention';
import type { ListenerSnapshot, ProcessSnapshot } from '../../ipc/listeners';
import { emptyFeed, type Feed, listenerKey, ListenerMonitor, processKey } from './listener-monitor';

const ListenerContext = createContext<ListenerMonitor | null>(null);

export function ListenerProvider({ requested, onAttention, children }: {
  requested: boolean; onAttention: (mode: WindowAttention) => void; children: ReactNode;
}) {
  const client = useQueryClient();
  const [monitor] = useState(() => new ListenerMonitor(client));

  useEffect(() => {
    if (requested) return observeWindowAttention((mode) => {
      monitor.setAttention(mode);
      onAttention(mode);
    });
  }, [monitor, onAttention, requested]);

  return <ListenerContext.Provider value={monitor}>{children}</ListenerContext.Provider>;
}

export function useListenerMonitor() {
  const monitor = useContext(ListenerContext);
  if (!monitor) throw new Error('Missing ListenerProvider.');
  const { data: endpoints } = useQuery<Feed<ListenerSnapshot>>({
    queryKey: listenerKey, queryFn: skipToken, initialData: emptyFeed, gcTime: Infinity,
  });
  const { data: owners } = useQuery<Feed<ProcessSnapshot>>({
    queryKey: processKey, queryFn: skipToken, initialData: emptyFeed, gcTime: Infinity,
  });
  return { endpoints: endpoints ?? emptyFeed, owners: owners ?? emptyFeed, refresh: monitor.refreshPorts };
}
