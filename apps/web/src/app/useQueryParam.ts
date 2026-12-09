import { useCallback } from 'react';
import { useSearchParams } from 'react-router';

export function useQueryParam(name: string): [string | null, (value: string | null, options?: { replace?: boolean }) => void] {
  const [searchParams, setSearchParams] = useSearchParams();
  const value = searchParams.get(name);

  const setValue = useCallback(
    (next: string | null, options: { replace?: boolean } = {}) => {
      setSearchParams(
        (previous) => {
          const params = new URLSearchParams(previous);
          if (next === null || next === '') {
            params.delete(name);
          } else {
            params.set(name, next);
          }
          return params;
        },
        { replace: options.replace ?? false },
      );
    },
    [name, setSearchParams],
  );

  return [value, setValue];
}

/** Updates several query parameters in one navigation. A null value removes the parameter. */
export function useQueryParamsUpdater(): (updates: Record<string, string | null>, options?: { replace?: boolean }) => void {
  const [, setSearchParams] = useSearchParams();

  return useCallback(
    (updates, options = {}) => {
      setSearchParams(
        (previous) => {
          const params = new URLSearchParams(previous);
          for (const [name, value] of Object.entries(updates)) {
            if (value === null || value === '') {
              params.delete(name);
            } else {
              params.set(name, value);
            }
          }
          return params;
        },
        { replace: options.replace ?? false },
      );
    },
    [setSearchParams],
  );
}
