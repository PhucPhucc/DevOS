import { createContext, useContext, useEffect, useState, type ReactNode } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { observeWindowAttention, type WindowAttention } from '../../app/window-attention';
import { getContainerDetails, type ContainerDetail } from '../../ipc/containers';
import {
  containerInventoryKey,
  ContainerMonitor,
  emptyContainerFeed,
  type ContainerFeed,
} from './container-monitor';

const ContainerContext = createContext<ContainerMonitor | null>(null);

export function ContainerProvider({
  requested,
  onAttention,
  children,
}: {
  requested: boolean;
  onAttention: (mode: WindowAttention) => void;
  children: ReactNode;
}) {
  const client = useQueryClient();
  const [monitor] = useState(() => new ContainerMonitor(client));

  useEffect(() => {
    if (!requested) {
      monitor.reset();
      return;
    }
    const stop = observeWindowAttention((mode) => {
      monitor.setAttention(mode);
      onAttention(mode);
    });
    return () => {
      stop();
      monitor.setAttention('hidden');
    };
  }, [monitor, onAttention, requested]);

  return <ContainerContext.Provider value={monitor}>{children}</ContainerContext.Provider>;
}

export function useContainerMonitor() {
  const monitor = useContext(ContainerContext);
  if (!monitor) throw new Error('Missing ContainerProvider.');
  const { data: inventory } = useQuery<ContainerFeed>({
    queryKey: containerInventoryKey,
    queryFn: skipToken,
    initialData: emptyContainerFeed,
    gcTime: Infinity,
  });
  return {
    inventory: inventory ?? emptyContainerFeed,
    refresh: monitor.refresh,
  };
}

export function containerDetailQueryKey(containerId: string) {
  return ['containers', 'detail', containerId] as const;
}

export function useContainerDetail(containerId: string | null, enabled: boolean) {
  return useQuery<ContainerDetail>({
    queryKey: containerDetailQueryKey(containerId ?? ''),
    queryFn: containerId && enabled ? () => getContainerDetails(containerId) : skipToken,
    staleTime: 1_500,
    retry: false,
  });
}
