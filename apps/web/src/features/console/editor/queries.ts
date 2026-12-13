import { useQuery } from '@tanstack/react-query';
import { useCallback, useEffect, useId, useMemo, useState } from 'react';
import { useApi } from '../../../api/ApiProvider';
import { isJobActive } from '../../../api/types';
import type { Catalog, EditorApi, EditorFile, EditorRelease, FileRecord, Job } from './types';

/** The shared client, seen through the calls the editor makes. */
export function useEditorApi(): EditorApi {
  return useApi();
}

export const editorKeys = {
  file: (fileId: string) => ['console', 'editor', 'file', fileId] as const,
  job: (jobId: string) => ['console', 'editor', 'job', jobId] as const,
  catalogs: ['console', 'editor', 'catalogs'] as const,
};

/**
 * Reads a file once. It never refetches by itself, because the revision it carries is the version
 * the user edits against and must not change underneath unsaved input.
 */
export function useEditorFile(fileId: string) {
  const api = useEditorApi();
  return useQuery<EditorFile>({
    queryKey: editorKeys.file(fileId),
    queryFn: ({ signal }) => api.getRefinementFile(fileId, signal),
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
}

/** Follows a job the editor started until it finishes. */
export function useEditorJob(initial: Job | null) {
  const api = useEditorApi();
  const id = initial?.id ?? null;
  return useQuery<Job>({
    queryKey: editorKeys.job(id ?? ''),
    queryFn: ({ signal }) => api.getJob(id as string, signal),
    enabled: id !== null,
    initialData: initial ?? undefined,
    refetchInterval: (query) => (query.state.data !== undefined && !isJobActive(query.state.data) ? false : 1000),
    retry: false,
  });
}

export function useCatalogOptions() {
  const api = useEditorApi();
  return useQuery<Catalog[]>({
    queryKey: editorKeys.catalogs,
    queryFn: ({ signal }) => api.listCatalogs(signal),
    staleTime: 5 * 60_000,
    retry: false,
  });
}

export function useEditorRelease(source: Catalog | null, id: string | null, preferCache: boolean, attempt: number) {
  const api = useEditorApi();
  const editorId = useId();
  return useQuery<EditorRelease>({
    queryKey: ['console', 'editor', 'release', editorId, source, id, preferCache, attempt],
    queryFn: ({ signal }) => api.getRelease(source as Catalog, id as string, preferCache, signal),
    enabled: source !== null && id !== null,
    // Keep the version reviewed in this attempt while editing. Every new attempt goes to the server.
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
}

const RECORD_CHUNK = 500;

export interface FileRecords {
  /** The records received so far. Unknown IDs are left out. */
  records: readonly FileRecord[];
  /** How many of the requested IDs have been looked up. */
  loaded: number;
  total: number;
  done: boolean;
  error: Error | null;
  retry: () => void;
}

/** Looks the selected files up a chunk at a time, so large selections show progress while loading. */
export function useFileRecords(ids: readonly string[]): FileRecords {
  const api = useEditorApi();
  const key = ids.join('\n');
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState<{ records: FileRecord[]; loaded: number; done: boolean; error: Error | null }>({
    records: [],
    loaded: 0,
    done: ids.length === 0,
    error: null,
  });

  useEffect(() => {
    const requested = key === '' ? [] : key.split('\n');
    const controller = new AbortController();
    setState({ records: [], loaded: 0, done: requested.length === 0, error: null });
    void (async () => {
      const records: FileRecord[] = [];
      try {
        for (let start = 0; start < requested.length; start += RECORD_CHUNK) {
          const chunk = requested.slice(start, start + RECORD_CHUNK);
          records.push(...(await api.lookupFiles(chunk, controller.signal)));
          if (controller.signal.aborted) return;
          setState({ records: [...records], loaded: start + chunk.length, done: start + chunk.length >= requested.length, error: null });
        }
      } catch (error) {
        if (!controller.signal.aborted) {
          setState((current) => ({ ...current, error: error instanceof Error ? error : new Error(String(error)) }));
        }
      }
    })();
    return () => controller.abort();
  }, [api, key, attempt]);

  const retry = useCallback(() => setAttempt((count) => count + 1), []);
  return useMemo(() => ({ ...state, total: ids.length, retry }), [state, ids.length, retry]);
}

/** The records that can be edited now. Unreadable, removed and replaced files are skipped by the server. */
export function editableRecords(records: readonly FileRecord[]): FileRecord[] {
  return records.filter((record) => record.availability === 'available');
}
