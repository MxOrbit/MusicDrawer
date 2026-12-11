import { describe, expect, it } from 'vitest';
import type { Job } from '../../api/types';
import { orderQueue } from './order';

const job = (id: string, status: Job['status'], created_at: number) => ({ id, status, created_at }) as Job;

describe('queue order', () => {
  it('lists collecting batches, running and queued jobs before recent finished ones', () => {
    const jobs = [
      job('done-new', 'completed', 90),
      job('queued', 'queued', 50),
      job('running', 'running', 40),
      job('collecting', 'waiting_for_writes', 10),
      job('done-old', 'failed', 20),
      job('done-mid', 'cancelled', 60),
    ];
    expect(orderQueue(jobs, 2).map(({ id }) => id)).toEqual(['collecting', 'running', 'queued', 'done-new', 'done-mid']);
    expect(orderQueue(jobs, 0).map(({ id }) => id)).toEqual(['collecting', 'running', 'queued']);
  });
});
