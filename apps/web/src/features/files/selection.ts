import { useCallback, useMemo } from 'react';
import { useViewState, useViewStore } from '../console/viewStore';

/** The file IDs a view has selected. They survive paging, filtering and leaving the view. */
export function useSelection(view: string) {
  const store = useViewStore();
  const [state] = useViewState(view);
  const ids = state.selected;
  const selected = useMemo(() => new Set(ids), [ids]);

  const replace = useCallback((next: Iterable<string>) => {
    const selected = [...new Set(next)];
    store.update(view, selected.length ? { selected } : { selected, selectedOnly: false });
  }, [store, view]);
  const current = useCallback(() => new Set(store.read(view).selected), [store, view]);

  const toggle = useCallback(
    (id: string) => {
      const next = current();
      if (!next.delete(id)) next.add(id);
      replace(next);
    },
    [current, replace],
  );

  const add = useCallback((more: Iterable<string>) => replace([...current(), ...more]), [current, replace]);

  const remove = useCallback(
    (fewer: Iterable<string>) => {
      const next = current();
      for (const id of fewer) next.delete(id);
      replace(next);
    },
    [current, replace],
  );

  const clear = useCallback(() => replace([]), [replace]);

  return { ids, selected, toggle, add, remove, replace, clear };
}
