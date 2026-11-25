import { createContext, useContext, useEffect, useState, type ReactNode } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { observeWindowAttention, type WindowAttention } from '../../app/window-attention';
import {
  getContainerDetails,
  type ContainerDetail,
  type ContainerLogs,
} from '../../ipc/containers';
import {
  containerLogsKey,
  ContainerLogsMonitor,
  containerLogsStatusKey,
  emptyContainerLogsStatus,
  type ContainerLogsStatus,
} from './container-logs';
import {
  containerInventoryKey,
  ContainerMonitor,
  emptyContainerFeed,
  type ContainerFeed,
} from './container-monitor';

type ContainerMonitors = {
  inventory: ContainerMonitor;
  logs: ContainerLogsMonitor;
};

const ContainerContext = createContext<ContainerMonitors | null>(null);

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
  const [monitors] = useState<ContainerMonitors>(() => ({
    inventory: new ContainerMonitor(client),
    logs: new ContainerLogsMonitor(client),
  }));

  useEffect(() => {
    if (!requested) {
      monitors.inventory.reset();
      monitors.logs.reset();
      return;
    }
    const stop = observeWindowAttention((mode) => {
      monitors.inventory.setAttention(mode);
      monitors.logs.setAttention(mode);
      onAttention(mode);
    });
    return () => {
      stop();
      monitors.inventory.setAttention('hidden');
      monitors.logs.setAttention('hidden');
    };
  }, [monitors, onAttention, requested]);

  return <ContainerContext.Provider value={monitors}>{children}</ContainerContext.Provider>;
}

export function useContainerMonitor() {
  const monitors = useContext(ContainerContext);
  if (!monitors) throw new Error('Missing ContainerProvider.');
  const { data: inventory } = useQuery<ContainerFeed>({
    queryKey: containerInventoryKey,
    queryFn: skipToken,
    initialData: emptyContainerFeed,
    gcTime: Infinity,
  });
  return {
    inventory: inventory ?? emptyContainerFeed,
    refresh: monitors.inventory.refresh,
    refreshLogs: monitors.logs.refresh,
  };
}

export function useContainerLogs(
  containerId: string | null,
  enabled: boolean,
  paused = false,
) {
  const monitors = useContext(ContainerContext);
  if (!monitors) throw new Error('Missing ContainerProvider.');
  const { logs: logsMonitor } = monitors;

  useEffect(() => {
    logsMonitor.setTarget({ containerId, enabled, paused });
  }, [containerId, enabled, logsMonitor, paused]);

  const { data: snapshot } = useQuery<ContainerLogs | null>({
    queryKey: containerLogsKey(containerId ?? ''),
    queryFn: skipToken,
    initialData: null,
    gcTime: Infinity,
  });
  const { data: status } = useQuery<ContainerLogsStatus>({
    queryKey: containerLogsStatusKey,
    queryFn: skipToken,
    initialData: emptyContainerLogsStatus,
    gcTime: Infinity,
  });

  return {
    snapshot: containerId ? (snapshot ?? null) : null,
    fetching: status?.fetching ?? false,
    loadingEarlier: status?.loadingEarlier ?? false,
    error: status?.failure?.message,
    onRetry: () => void logsMonitor.refresh(),
    onLoadEarlier: () => logsMonitor.loadEarlier(),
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
