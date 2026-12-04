import { createContext, useContext, useEffect, useState, type ReactNode } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { observeWindowAttention, type WindowAttention } from '../../app/window-attention';
import { useSettingsStorage } from '../settings/settings-storage';
import { emptyMonitor, SystemMonitor, systemMonitorKey, type MonitorData } from './system-monitor';

const MonitorContext = createContext<SystemMonitor | null>(null);

export function SystemMonitorProvider({ requested, onAttention, children }: {
  requested: boolean; onAttention: (mode: WindowAttention) => void; children: ReactNode;
}) {
  const client = useQueryClient();
  const [monitor] = useState(() => new SystemMonitor(client));
  const { settings } = useSettingsStorage();
  const mode = settings.data?.monitoringMode ?? 'adaptive';
  const interval = settings.data?.monitoringIntervalMs ?? 2_000;

  useEffect(() => {
    monitor.setRequested(requested);
    monitor.setPreferences(mode, interval);
  }, [monitor, requested, mode, interval]);
  useEffect(() => () => monitor.setRequested(false), [monitor]);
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
  return {
    data: useMonitorQuery() ?? emptyMonitor,
    refresh: monitor.refresh,
    selectGpu: monitor.setGpuSelected,
    selectProcesses: monitor.setProcessesSelected,
  };
}

function useMonitorQuery<T = MonitorData>(select?: (monitor: MonitorData) => T) {
  const { data } = useQuery({
    queryKey: systemMonitorKey,
    queryFn: skipToken,
    initialData: emptyMonitor,
    gcTime: Infinity,
    select,
  });
  return data;
}

const selectCadence = (data: MonitorData) => data.cadence;

export function useSystemMonitorCadence() {
  return useMonitorQuery(selectCadence) ?? emptyMonitor.cadence;
}
