import { createContext, useContext, useEffect, useState, type ReactNode } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { observeWindowAttention, type WindowAttention } from '../../app/window-attention';
import { emptyMonitor, SystemMonitor, systemMonitorKey } from './system-monitor';

const MonitorContext = createContext<SystemMonitor | null>(null);

export function SystemMonitorProvider({ requested, onAttention, children }: {
  requested: boolean; onAttention: (mode: WindowAttention) => void; children: ReactNode;
}) {
  const client = useQueryClient();
  const [monitor] = useState(() => new SystemMonitor(client));

  useEffect(() => {
    if (requested) return observeWindowAttention((mode) => {
      monitor.setAttention(mode);
      onAttention(mode);
    });
  }, [monitor, onAttention, requested]);

  return <MonitorContext.Provider value={monitor}>{children}</MonitorContext.Provider>;
}

export function useSystemMonitor() {
  const monitor = useContext(MonitorContext);
  if (!monitor) throw new Error('Missing SystemMonitorProvider.');
  const { data } = useQuery({
    queryKey: systemMonitorKey,
    queryFn: skipToken,
    initialData: emptyMonitor,
    gcTime: Infinity,
  });
  return { data: data ?? emptyMonitor, refresh: monitor.refresh };
}
