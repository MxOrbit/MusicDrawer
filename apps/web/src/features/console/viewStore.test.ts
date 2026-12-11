import { describe, expect, it } from 'vitest';
import { CONSOLE_VIEW, EMPTY_VIEW_STATE, ViewStore, jobView } from './viewStore';

function memoryStorage() {
  const entries = new Map<string, string>();
  return {
    get length() {
      return entries.size;
    },
    key: (index: number) => [...entries.keys()][index] ?? null,
    getItem: (key: string) => entries.get(key) ?? null,
    setItem: (key: string, value: string) => void entries.set(key, value),
    removeItem: (key: string) => void entries.delete(key),
  };
}

describe('view store', () => {
  it('keeps the console and each job independent and restores them after a reload', () => {
    const storage = memoryStorage();
    const first = new ViewStore(storage);
    first.update(CONSOLE_VIEW, { directory: 'Jazz', selected: ['a', 'b'], search: 'blue' });
    first.update(jobView('job-1'), { outcomes: ['failed', 'no_data'], reason: 'no_match', selected: ['c'] });
    first.writeScroll(CONSOLE_VIEW, 1234.4);

    const reloaded = new ViewStore(storage);
    expect(reloaded.read(CONSOLE_VIEW)).toMatchObject({ directory: 'Jazz', selected: ['a', 'b'], search: 'blue', outcomes: null, reason: '' });
    expect(reloaded.read(jobView('job-1'))).toMatchObject({ outcomes: ['failed', 'no_data'], reason: 'no_match', selected: ['c'], directory: '' });
    expect(reloaded.read(jobView('job-2'))).toEqual(EMPTY_VIEW_STATE);
    expect(reloaded.readScroll(CONSOLE_VIEW)).toBe(1234);
    expect(reloaded.readScroll(jobView('job-1'))).toBe(0);
  });

  it('keeps an empty outcome choice apart from the default and ignores unknown types', () => {
    const storage = memoryStorage();
    const first = new ViewStore(storage);
    first.update(jobView('none'), { outcomes: [] });
    expect(new ViewStore(storage).read(jobView('none')).outcomes).toEqual([]);
    storage.setItem('musicdrawer.view.job.old', '{"outcome":"failed","outcomes":["failed","bogus"]}');
    expect(new ViewStore(storage).read(jobView('old')).outcomes).toEqual(['failed']);
  });

  it('stores All results as one state that is not a list of types', () => {
    const storage = memoryStorage();
    new ViewStore(storage).update(jobView('all'), { outcomes: 'all' });
    expect(new ViewStore(storage).read(jobView('all')).outcomes).toBe('all');
    storage.setItem('musicdrawer.view.job.bad', '{"outcomes":"everything"}');
    expect(new ViewStore(storage).read(jobView('bad')).outcomes).toBeNull();
  });

  it('notifies only subscribers of the changed view', () => {
    const store = new ViewStore(memoryStorage());
    const calls: string[] = [];
    store.subscribe(CONSOLE_VIEW, () => calls.push('console'));
    store.subscribe(jobView('job-1'), () => calls.push('job'));
    store.update(jobView('job-1'), { selectedOnly: true });
    expect(calls).toEqual(['job']);
  });

  it('survives corrupt or unavailable storage', () => {
    const storage = memoryStorage();
    storage.setItem('musicdrawer.view.console', '{"selected":[1,"x"],"conditions":[{"field":"album"},{"field":"bogus","value":"x"}]}');
    expect(new ViewStore(storage).read(CONSOLE_VIEW)).toMatchObject({ selected: ['x'], conditions: [] });

    const detached = new ViewStore(null);
    detached.update(CONSOLE_VIEW, { search: 'kept in memory' });
    expect(detached.read(CONSOLE_VIEW).search).toBe('kept in memory');
  });

  it('prunes only job views written before the cutoff', () => {
    const storage = memoryStorage();
    const store = new ViewStore(storage);
    store.update(jobView('old'), { selected: ['a'] });
    store.writeScroll(jobView('old'), 50);
    store.update(CONSOLE_VIEW, { search: 'x' });
    store.pruneJobViews(Date.now() + 1000);
    expect(store.read(jobView('old'))).toEqual(EMPTY_VIEW_STATE);
    expect(store.readScroll(jobView('old'))).toBe(0);
    expect(store.read(CONSOLE_VIEW).search).toBe('x');
    expect([...Array(storage.length).keys()].map((index) => storage.key(index))).not.toContain('musicdrawer.view.job.old.scroll');
  });
});
