import { useQueryClient } from '@tanstack/react-query';
import { useEffect } from 'react';
import type { Job } from '../../api/types';
import { applyJobSnapshot, jobKeys } from './queries';

export function JobStream({ jobId }: { jobId: string }) {
  const queryClient = useQueryClient();

  useEffect(() => {
    if (typeof EventSource === 'undefined') {
      return;
    }
    const source = new EventSource(`/api/jobs/${encodeURIComponent(jobId)}/events`);
    let hasOpened = false;

    source.addEventListener('open', () => {
      if (hasOpened) {
        void queryClient.invalidateQueries({ queryKey: jobKeys.detail(jobId) });
        void queryClient.invalidateQueries({ queryKey: jobKeys.list });
        void queryClient.invalidateQueries({ queryKey: jobKeys.queue });
        void queryClient.invalidateQueries({ queryKey: jobKeys.allItems(jobId) });
      }
      hasOpened = true;
    });
    source.addEventListener('job', (event) => {
      try {
        applyJobSnapshot(queryClient, JSON.parse((event as MessageEvent<string>).data) as Job);
      } catch {
        void queryClient.invalidateQueries({ queryKey: jobKeys.detail(jobId) });
      }
    });

    return () => source.close();
  }, [queryClient, jobId]);

  return null;
}
