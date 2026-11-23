import { queryOptions } from '@tanstack/react-query';
import { getListenerCounts } from '../../ipc/listeners';

export const overviewListenerCounts = queryOptions({
  queryKey: ['overview', 'listener-counts'],
  queryFn: getListenerCounts,
  networkMode: 'always',
  retry: false,
  refetchInterval: false,
  refetchOnWindowFocus: false,
  refetchOnReconnect: false,
});
