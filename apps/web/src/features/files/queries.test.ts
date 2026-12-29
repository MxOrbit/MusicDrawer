import { QueryClient, QueryObserver } from '@tanstack/react-query';
import { expect, it, vi } from 'vitest';
import { jobFileKeys, libraryKeys, refreshCurrentFiles } from './queries';

it('discards a first response captured before an inventory change without reloading historical totals', async () => {
  const client = new QueryClient();
  let release!: (value: number) => void;
  const before = new Promise<number>((resolve) => { release = resolve; });
  const read = vi.fn().mockReturnValueOnce(before).mockResolvedValue(1);
  const outcomes = vi.fn().mockResolvedValue(2);
  const counts = new QueryObserver(client, { queryKey: [...libraryKeys.all, 'missing-counts'], queryFn: read });
  const history = new QueryObserver(client, { queryKey: [...jobFileKeys.all('tag'), 'outcomes'], queryFn: outcomes });
  const unsubscribe = [counts.subscribe(() => {}), history.subscribe(() => {})];
  try {
    const refresh = refreshCurrentFiles(client);
    release(2);
    await refresh;
    expect(counts.getCurrentResult().data).toBe(1);
    expect(outcomes).toHaveBeenCalledTimes(1);
  } finally {
    for (const stop of unsubscribe) stop();
    client.clear();
  }
});
