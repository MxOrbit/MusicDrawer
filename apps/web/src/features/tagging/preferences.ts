import { useApi } from '../../api/ApiProvider';
import { useJobPreferences } from '../archive/preferences';

/**
 * The shared source order and the matching mode for one-off tag jobs. Every time a form opens it reads the
 * latest value, and the answer is dropped as soon as the form closes.
 */
export function useTaggingPreferences(enabled: boolean) {
  const api = useApi();
  return useJobPreferences(['tagging', 'preferences'], (signal) => api.getTaggingPreferences(signal), enabled);
}
