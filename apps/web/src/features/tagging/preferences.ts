import { useQuery } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';

export const taggingPreferenceKey = ['tagging', 'preferences'] as const;

/**
 * The shared source order and the matching mode for one-off tag jobs. Every time a form opens it reads the
 * latest value, and the answer is dropped as soon as the form closes.
 */
export function useTaggingPreferences(enabled: boolean) {
  const api = useApi();
  return useQuery({
    queryKey: taggingPreferenceKey,
    queryFn: ({ signal }) => api.getTaggingPreferences(signal),
    enabled,
    gcTime: 0,
    staleTime: 0,
    refetchOnMount: 'always',
    refetchOnWindowFocus: false,
    retry: false,
  });
}
