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
