import { createContext, useContext, type ReactNode } from 'react';
import { mutationOptions, useMutation, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { getCapabilities, getSettings, updateSettings } from '../../ipc/settings';

const capabilitiesKey = ['capabilities'] as const;
export const settingsKey = ['settings'] as const;

export function motionSaveOptions(queryClient: QueryClient) {
  return mutationOptions({
    mutationFn: updateSettings,
    onMutate: () => queryClient.cancelQueries({ queryKey: settingsKey }),
    onSuccess: (committed) => {
      queryClient.setQueryData(settingsKey, committed);
      void queryClient.invalidateQueries({ queryKey: settingsKey });
      if (!committed.dockerEnabled) {
        queryClient.removeQueries({ queryKey: ['containers'] });
      }
    },
  });
}

export const settingsSaveOptions = motionSaveOptions;

function useStorageQueries() {
  const queryClient = useQueryClient();
  const capability = useQuery({
    queryKey: capabilitiesKey,
    queryFn: getCapabilities,
    refetchInterval: (query) => query.state.data?.[0].reason === 'initializing' ? 300 : false,
  });
  const ready = !capability.isError && capability.data?.[0].status === 'available';
  const settings = useQuery({ queryKey: settingsKey, queryFn: getSettings, enabled: ready });
  const save = useMutation(motionSaveOptions(queryClient));

  async function refresh() {
    const result = await capability.refetch();
    if (!result.isError && result.data?.[0].status === 'available') {
      await settings.refetch({ cancelRefetch: false });
    }
  }

  return { capability, ready, settings, save, refresh };
}

const SettingsContext = createContext<ReturnType<typeof useStorageQueries> | null>(null);

export function SettingsProvider({ children }: { children: ReactNode }) {
  return <SettingsContext.Provider value={useStorageQueries()}>{children}</SettingsContext.Provider>;
}

export function useSettingsStorage() {
  const state = useContext(SettingsContext);
  if (!state) throw new Error('SettingsProvider is missing.');
  return state;
}

export type StorageFeedback = {
  status: 'loading' | 'available' | 'denied' | 'unavailable' | 'error';
  title: string;
  detail: string;
};

export function storageFeedback(capability: Pick<ReturnType<typeof useStorageQueries>['capability'], 'isError' | 'error' | 'data'>): StorageFeedback {
  if (capability.isError) {
    return { status: 'error', title: 'Could not check storage', detail: capability.error?.message ?? 'Try checking storage again.' };
  }

  const storage = capability.data?.[0];
  if (!storage || storage.reason === 'initializing') {
    return { status: 'loading', title: 'Checking storage…', detail: 'DevOS is opening the local settings database.' };
  }
  if (storage.status === 'available') {
    return { status: 'available', title: 'Available', detail: 'DevOS can read and save preferences on this device.' };
  }
  if (storage.status === 'denied') {
    return { status: 'denied', title: 'Permission denied', detail: 'Check the permissions on your DevOS app data directory, then restart DevOS.' };
  }
  return { status: 'unavailable', title: 'Storage unavailable', detail: 'The local settings database could not open. Restart DevOS to try again.' };
}
