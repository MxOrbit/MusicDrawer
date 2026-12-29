import { createContext, useCallback, useContext, useMemo, useSyncExternalStore } from 'react';
import { MISSING_TAGS, TAG_FILTER_FIELDS, type MissingTag, type TagCondition } from '../../api/query';
import { parseCleanupView, type CleanupView } from '../cleanup/view';
import { JOB_OUTCOMES, type OutcomeChoice } from '../jobs/outcomes';

/** What a view remembers while the user visits another view. Selections hold file IDs. */
export interface ViewState {
  directory: string;
  search: string;
  conditions: readonly TagCondition[];
  missing?: MissingTag;
  /** The result types a job view shows. Null shows every type except unchanged, `'all'` shows every type including ones that appear later. An empty list shows none. */
  outcomes: OutcomeChoice;
  /** A narrower reason of a job view. Empty applies no reason. */
  reason: string;
  selected: readonly string[];
  selectedOnly: boolean;
  cleanup?: CleanupView;
  /** Only the console remembers whether its queue section is collapsed. Null follows queue activity. */
  queueCollapsed: boolean | null;
}

export const EMPTY_VIEW_STATE: ViewState = {
  directory: '',
  search: '',
  conditions: [],
  outcomes: null,
  reason: '',
  selected: [],
  selectedOnly: false,
  queueCollapsed: null,
};

export const CONSOLE_VIEW = 'console';
export const jobView = (jobId: string) => `job.${jobId}`;

const KEY_PREFIX = 'musicdrawer.view.';
const SCROLL_SUFFIX = '.scroll';
const WRITTEN_AT_SUFFIX = '.written';

type StorageLike = Pick<Storage, 'getItem' | 'setItem' | 'removeItem' | 'key' | 'length'>;

export interface AlbumOrigin {
  trackId: string;
  top: number;
}

function parseOutcomes(stored: unknown): OutcomeChoice {
  if (stored === 'all') return 'all';
  return Array.isArray(stored) ? JOB_OUTCOMES.filter((outcome) => stored.includes(outcome)) : null;
}

function parseState(raw: string | null): ViewState {
  if (raw === null) {
    return EMPTY_VIEW_STATE;
  }
  try {
    const value: unknown = JSON.parse(raw);
    if (typeof value !== 'object' || value === null) {
      return EMPTY_VIEW_STATE;
    }
    const stored = value as Partial<ViewState>;
    return {
      directory: typeof stored.directory === 'string' ? stored.directory : '',
      search: typeof stored.search === 'string' ? stored.search : '',
      missing: MISSING_TAGS.find((field) => field === stored.missing),
      conditions: Array.isArray(stored.conditions)
        ? stored.conditions.filter(
            (condition): condition is TagCondition =>
              TAG_FILTER_FIELDS.includes(condition?.field) && typeof condition.value === 'string',
          )
        : [],
      outcomes: parseOutcomes(stored.outcomes),
      reason: typeof stored.reason === 'string' ? stored.reason : '',
      selected: Array.isArray(stored.selected)
        ? stored.selected.filter((id): id is string => typeof id === 'string')
        : [],
      selectedOnly: stored.selectedOnly === true,
      cleanup: parseCleanupView(stored.cleanup),
      queueCollapsed: typeof stored.queueCollapsed === 'boolean' ? stored.queueCollapsed : null,
    };
  } catch {
    return EMPTY_VIEW_STATE;
  }
}

/**
 * Remembers the list state of each view for the browser tab. Every view owns an independent entry,
 * so a filter, a selection or a scroll position never leaks into another view. The scroll offset is
 * stored apart from the rest because it changes far more often than a selection of thousands of IDs.
 */
export class ViewStore {
  private readonly states = new Map<string, ViewState>();
  private readonly listeners = new Map<string, Set<() => void>>();
  private albumOrigin: { locationKey: string; position: AlbumOrigin } | null = null;

  constructor(private readonly storage: StorageLike | null) {}

  read(view: string): ViewState {
    const cached = this.states.get(view);
    if (cached !== undefined) {
      return cached;
    }
    const state = parseState(this.safely(() => this.storage?.getItem(KEY_PREFIX + view) ?? null, null));
    this.states.set(view, state);
    return state;
  }

  update(view: string, patch: Partial<ViewState>): void {
    const next = { ...this.read(view), ...patch };
    this.states.set(view, next);
    this.safely(() => {
      this.storage?.setItem(KEY_PREFIX + view, JSON.stringify(next));
      this.storage?.setItem(KEY_PREFIX + view + WRITTEN_AT_SUFFIX, String(Date.now()));
    }, undefined);
    this.listeners.get(view)?.forEach((listener) => listener());
  }

  subscribe(view: string, listener: () => void): () => void {
    const listeners = this.listeners.get(view) ?? new Set();
    listeners.add(listener);
    this.listeners.set(view, listeners);
    return () => {
      listeners.delete(listener);
    };
  }

  readScroll(view: string, fallback = 0): number {
    const stored = this.safely(() => this.storage?.getItem(KEY_PREFIX + view + SCROLL_SUFFIX) ?? null, null);
    const offset = Number(stored);
    return stored !== null && Number.isFinite(offset) && offset >= 0 ? offset : fallback;
  }

  writeScroll(view: string, offset: number): void {
    this.safely(() => this.storage?.setItem(KEY_PREFIX + view + SCROLL_SUFFIX, String(Math.max(0, Math.round(offset)))), undefined);
  }

  rememberAlbumOrigin(locationKey: string, position: AlbumOrigin): void {
    this.albumOrigin = { locationKey, position };
  }

  readAlbumOrigin(locationKey: string): AlbumOrigin | null {
    return this.albumOrigin?.locationKey === locationKey ? this.albumOrigin.position : null;
  }

  /** Drops the stored state of job views that were last written before the cutoff. */
  pruneJobViews(olderThan: number): void {
    const storage = this.storage;
    if (storage === null) {
      return;
    }
    const jobPrefix = KEY_PREFIX + 'job.';
    const stale = new Set<string>();
    this.safely(() => {
      for (let index = 0; index < storage.length; index += 1) {
        const key = storage.key(index);
        if (key?.startsWith(jobPrefix) && key.endsWith(WRITTEN_AT_SUFFIX) && Number(storage.getItem(key)) < olderThan) {
          stale.add(key.slice(0, -WRITTEN_AT_SUFFIX.length));
        }
      }
      for (const base of stale) {
        for (const suffix of ['', SCROLL_SUFFIX, WRITTEN_AT_SUFFIX]) {
          storage.removeItem(base + suffix);
        }
        this.states.delete(base.slice(KEY_PREFIX.length));
      }
    }, undefined);
  }

  /** Storage can be unavailable or full. The in-memory state keeps working for the page session. */
  private safely<T>(action: () => T, fallback: T): T {
    try {
      return action();
    } catch {
      return fallback;
    }
  }
}

export function browserViewStore(): ViewStore {
  try {
    return new ViewStore(window.sessionStorage);
  } catch {
    return new ViewStore(null);
  }
}

export const ViewStoreContext = createContext<ViewStore>(browserViewStore());

export function useViewStore(): ViewStore {
  return useContext(ViewStoreContext);
}

export function useViewState(view: string): [ViewState, (patch: Partial<ViewState>) => void] {
  const store = useViewStore();
  const subscribe = useCallback((listener: () => void) => store.subscribe(view, listener), [store, view]);
  const state = useSyncExternalStore(subscribe, () => store.read(view));
  const update = useCallback((patch: Partial<ViewState>) => store.update(view, patch), [store, view]);
  return useMemo(() => [state, update], [state, update]);
}
