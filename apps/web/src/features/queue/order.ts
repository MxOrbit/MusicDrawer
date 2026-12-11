import { isJobActive, type Job } from '../../api/types';

const rank = (job: Job) => (job.status === 'waiting_for_writes' ? 0 : job.status === 'running' ? 1 : job.status === 'queued' ? 2 : 3);

/** Collecting batches first, then running, then queued jobs, then the most recent finished ones. */
export function orderQueue(jobs: readonly Job[], recentFinished: number): Job[] {
  const sorted = [...jobs].sort((left, right) => rank(left) - rank(right) || right.created_at - left.created_at);
  return [...sorted.filter(isJobActive), ...sorted.filter((job) => !isJobActive(job)).slice(0, recentFinished)];
}
