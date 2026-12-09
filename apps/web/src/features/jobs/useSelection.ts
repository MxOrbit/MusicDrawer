import { useCallback, useState } from 'react';
import { currentPath, type JobItem } from '../../api/types';

/** Maps each selected file's original path to its actual path, which is blank when unknown. */
export type Selection = ReadonlyMap<string, string>;

type SelectableItem = Pick<JobItem, 'path' | 'actual_path'>;

export function selectedCurrentPaths(selection: Selection): string[] {
  return [...selection].map(([path, actualPath]) => currentPath({ path, actual_path: actualPath }));
}

export function selectedKnownPaths(selection: Selection): string[] {
  return [...selection.values()].filter((actualPath) => actualPath !== '');
}

export function useSelection() {
  const [selection, setSelection] = useState<Selection>(new Map());

  const toggle = useCallback((item: SelectableItem) => {
    setSelection((current) => {
      const next = new Map(current);
      if (!next.delete(item.path)) {
        next.set(item.path, item.actual_path);
      }
      return next;
    });
  }, []);

  const addMany = useCallback((items: readonly SelectableItem[]) => {
    setSelection((current) => {
      const next = new Map(current);
      for (const item of items) {
        next.set(item.path, item.actual_path);
      }
      return next;
    });
  }, []);

  const replace = useCallback((items: readonly SelectableItem[]) => {
    setSelection(new Map(items.map((item) => [item.path, item.actual_path])));
  }, []);

  const clear = useCallback(() => setSelection(new Map()), []);

  return { selection, toggle, addMany, replace, clear };
}
