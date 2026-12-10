import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useApi } from '../../api/ApiProvider';
import type { Catalog, RefinementFile, RefinementEdit, SearchKind } from '../../api/refinement';
import type { Job } from '../../api/types';
import { applyJobSnapshot, jobKeys } from '../jobs/queries';
import { orderCatalogs } from '../tagging/catalogs';

const CONCURRENT_FILE_LOADS = 6;

export type LoadedFile =
  | { status: 'loading' }
  | { status: 'ready'; file: RefinementFile }
  | { status: 'error'; error: Error };

export function useRefinementFolder(path: string) {
  const api = useApi();
  return useQuery({
    queryKey: ['refinement', 'folder', path],
    queryFn: ({ signal }) => api.getRefinementFolder(path, signal),
    retry: false,
    staleTime: 0,
  });
}

export function useCatalogs() {
  const api = useApi();
  return useQuery({
    queryKey: ['refinement', 'catalogs'],
    queryFn: ({ signal }) => api.listCatalogs(signal),
    select: orderCatalogs,
    retry: false,
  });
}

export interface ReleaseSearch {
  source: Catalog;
  kind: SearchKind;
  q: string;
}

export function useReleaseSearch(search: ReleaseSearch | null) {
  const api = useApi();
  return useQuery({
    queryKey: ['refinement', 'search', search],
    queryFn: ({ signal }) => api.searchReleases(search as ReleaseSearch, signal),
    enabled: search !== null,
    retry: false,
  });
}

export function useRelease(source: Catalog | null, id: string | null) {
  const api = useApi();
  return useQuery({
    queryKey: ['refinement', 'release', source, id],
    queryFn: ({ signal }) => api.getRelease(source as Catalog, id as string, signal),
    enabled: source !== null && id !== null,
    retry: false,
  });
}

/**
 * Loads the current tags of the given files a few at a time and keeps them while the paths change,
 * so files that are already loaded are never requested twice. Leaving the editor cancels the requests
 * that are in flight and drops the ones still waiting.
 */
export function useRefinementFiles(paths: readonly string[]) {
  const api = useApi();
  const [loaded, setLoaded] = useState<Readonly<Record<string, LoadedFile>>>({});
  const requested = useRef(new Set<string>());
  const queue = useRef<string[]>([]);
  const running = useRef(0);
  const controller = useRef<AbortController | null>(null);

  const pump = useCallback(() => {
    const current = controller.current;
    if (current === null || current.signal.aborted) {
      return;
    }
    while (running.current < CONCURRENT_FILE_LOADS && queue.current.length > 0) {
      const path = queue.current.shift() as string;
      running.current += 1;
      api
        .getRefinementFile(path, current.signal)
        .then((file): LoadedFile => ({ status: 'ready', file }))
        .catch((error: unknown): LoadedFile => ({ status: 'error', error: error instanceof Error ? error : new Error(String(error)) }))
        .then((result) => {
          if (!current.signal.aborted) {
            setLoaded((existing) => ({ ...existing, [path]: result }));
          }
        })
        .finally(() => {
          running.current -= 1;
          pump();
        });
    }
  }, [api]);

  useEffect(() => {
    const own = new AbortController();
    controller.current = own;
    return () => {
      own.abort();
      queue.current = [];
      requested.current.clear();
    };
  }, []);

  useEffect(() => {
    const missing = paths.filter((path) => !requested.current.has(path));
    if (missing.length === 0) {
      return;
    }
    for (const path of missing) {
      requested.current.add(path);
    }
    setLoaded((current) => ({ ...current, ...Object.fromEntries(missing.map((path) => [path, { status: 'loading' } as const])) }));
    queue.current.push(...missing);
    pump();
  }, [paths, pump]);

  const reload = useCallback(
    (path: string) => {
      setLoaded((current) => ({ ...current, [path]: { status: 'loading' } }));
      queue.current.push(path);
      pump();
    },
    [pump],
  );

  return { loaded, reload };
}

export function useCreateRefinementJob(onCreated: (job: Job) => void) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (files: RefinementEdit[]) => api.createRefinementJob(files),
    onSuccess: (job) => {
      applyJobSnapshot(queryClient, job);
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      onCreated(job);
    },
  });
}
