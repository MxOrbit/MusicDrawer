import { useCallback, useState } from 'react';
import { currentPath, type JobItem } from '../../api/types';

export type Selection = ReadonlyMap<string, string>;

type SelectableItem = Pick<JobItem, 'path' | 'actual_path'>;

export function useSelection() {
  const [selection, setSelection] = useState<Selection>(new Map());

  const toggle = useCallback((item: SelectableItem) => {
    setSelection((current) => {
      const next = new Map(current);
      if (!next.delete(item.path)) {
        next.set(item.path, currentPath(item));
      }
      return next;
    });
  }, []);

  const addMany = useCallback((items: readonly SelectableItem[]) => {
    setSelection((current) => {
      const next = new Map(current);
      for (const item of items) {
        next.set(item.path, currentPath(item));
      }
      return next;
    });
  }, []);

  const replace = useCallback((items: readonly SelectableItem[]) => {
    setSelection(new Map(items.map((item) => [item.path, currentPath(item)])));
  }, []);

  const clear = useCallback(() => setSelection(new Map()), []);

  return { selection, toggle, addMany, replace, clear };
}
