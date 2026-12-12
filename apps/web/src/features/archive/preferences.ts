import { useQuery } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';

export const archivePreferenceKey = ['archive', 'preferences'] as const;

export function useArchivePreferences(enabled: boolean) {
  const api = useApi();
  return useQuery({
    queryKey: archivePreferenceKey,
    queryFn: ({ signal }) => api.getArchivePreferences(signal),
    enabled,
    gcTime: 0,
    staleTime: 0,
    refetchOnMount: 'always',
    refetchOnWindowFocus: false,
    retry: false,
  });
}

export interface RememberControl {
  checked: boolean;
  disabled: boolean;
  onChange: (remember: boolean) => void;
  /** Replaces the usual wording, for a choice that also applies elsewhere. */
  label?: string;
}

export function resolveRemember(choice: boolean | undefined, saved: string | null | undefined) {
  const hasSaved = typeof saved === 'string';
  return {
    checked: choice ?? hasSaved,
    request: choice ?? (hasSaved ? true : undefined),
  };
}
