import { useQuery, type QueryKey } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';

export function useArchivePreferences(enabled: boolean) {
  const api = useApi();
  return useJobPreferences(['archive', 'preferences'], (signal) => api.getArchivePreferences(signal), enabled);
}

export function useJobPreferences<T>(queryKey: QueryKey, read: (signal: AbortSignal) => Promise<T>, enabled: boolean) {
  const query = useQuery({
    queryKey,
    queryFn: ({ signal }) => read(signal),
    enabled,
    subscribed: enabled,
    gcTime: 0,
    staleTime: 0,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    retry: false,
  });
  const pending = enabled && (query.isPending || query.isFetching);
  return { pending, data: enabled && !pending && query.isSuccess ? query.data : undefined };
}

export interface RememberControl {
  checked: boolean;
  disabled: boolean;
  onChange: (remember: boolean) => void;
  /** Replaces the usual wording, for a choice that also applies elsewhere. */
  label?: string;
}

export function resolveRemember(choice: boolean | undefined, hasSaved: boolean) {
  return choice ?? (hasSaved ? true : undefined);
}
