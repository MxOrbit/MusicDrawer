import { useMutation, useQueryClient } from '@tanstack/react-query';
import type { TFunction } from 'i18next';
import { useRef } from 'react';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { FileScanResult } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { jobFileKeys, libraryKeys } from '../files/queries';

/**
 * Scans one file through the server, without a job. When the request ends, whatever the outcome,
 * every list that shows the file is read again, because the server may have changed the library
 * before it answered. Job results keep what the run recorded. Only their current file is refreshed.
 */
export function useScanFile() {
  const api = useApi();
  const queryClient = useQueryClient();
  const controller = useRef<AbortController | null>(null);

  const mutation = useMutation<FileScanResult, Error, string>({
    mutationFn: (path) => {
      const own = new AbortController();
      controller.current = own;
      return api.scanFile(path, own.signal);
    },
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: libraryKeys.all });
      void queryClient.invalidateQueries({ queryKey: jobFileKeys.everyJob });
      void queryClient.invalidateQueries({ queryKey: ['viewer'] });
    },
  });

  /** Stops waiting for the answer. The server may still finish the scan. */
  const stop = () => controller.current?.abort();
  return { ...mutation, stop };
}

export const isStopped = (error: unknown) => error instanceof DOMException && error.name === 'AbortError';

const SCAN_ERROR_CODES = ['invalid_query', 'viewer_file_unavailable', 'source_file_changed', 'file_busy'];

/** The message for a failed scan. Codes of the scan route get their own text. */
export function scanErrorMessage(t: TFunction, error: Error): string {
  if (error instanceof ApiError) {
    return error.code !== null && SCAN_ERROR_CODES.includes(error.code) ? t(`scanFile.error.${error.code}`) : errorLabel(t, error);
  }
  return t('scanFile.error.failed');
}
