import { useEffect, useState } from 'react';
import { useApi } from '../../api/ApiProvider';
import type { JobPreferenceResponse, JobPreferenceScope } from '../../api/types';

interface ConfigurationRead extends JobPreferenceResponse {
  request: JobPreferenceScope;
  error: Error | null;
}

function readRemember(key: string | null): boolean {
  try {
    return key === null || localStorage.getItem(key) !== 'false';
  } catch {
    return true;
  }
}

/** Pass a request held stable for the lifetime of the open panel. */
export function useJobConfiguration(request: JobPreferenceScope | null) {
  const api = useApi();
  const [result, setResult] = useState<ConfigurationRead>();
  const key = request === null ? null : `musicdrawer:remember-job-configuration:${request.kind}`;
  const [choice, setChoice] = useState(() => ({ key, value: readRemember(key) }));

  useEffect(() => {
    if (request === null) return;
    const controller = new AbortController();
    const { signal } = controller;

    async function read(scope: JobPreferenceScope) {
      try {
        const response = await api.getJobConfiguration(scope, signal);
        if (!signal.aborted) setResult({ request: scope, ...response, error: null });
      } catch (error) {
        if (!signal.aborted) {
          setResult({ request: scope, config: null, error: error instanceof Error ? error : new Error(String(error)) });
        }
      }
    }

    // Let React finish the StrictMode setup/cleanup cycle before starting the request.
    queueMicrotask(() => {
      if (!signal.aborted) void read(request);
    });
    return () => controller.abort();
  }, [api, request]);

  function setRemember(value: boolean) {
    if (key === null) return;
    setChoice({ key, value });
    try {
      localStorage.setItem(key, String(value));
    } catch {
      // The current panel can still use the choice when browser storage is unavailable.
    }
  }

  const current = result?.request === request ? result : undefined;
  return {
    config: current?.config ?? null,
    sourceDirectory: current?.source_directory,
    selectionDirectory: current?.selection_directory,
    pending: request !== null && current === undefined,
    error: current?.error ?? null,
    remember: choice.key === key ? choice.value : readRemember(key),
    setRemember,
  };
}
