import createClient from 'openapi-fetch';
import { apiErrorFrom } from './errors';
import type { paths } from './schema';
import type { Job, JobItem, ReasonCounts } from './types';

export const MAX_ITEMS_PER_REQUEST = 500;

export function createApi(baseUrl: string = globalThis.location.origin) {
  const client = createClient<paths>({
    baseUrl,
    fetch: (request) => globalThis.fetch(request),
  });

  function unwrap<T>(result: { data?: T; error?: unknown; response: Response }): T {
    if (result.data === undefined) {
      throw apiErrorFrom(result.response.status, result.error);
    }
    return result.data;
  }

  const api = {
    async listDirectories(path: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/directories', { params: { query: { path } }, signal }));
    },

    async listJobs(signal?: AbortSignal): Promise<Job[]> {
      return unwrap(await client.GET('/api/jobs', { signal }));
    },

    async getJob(id: string, signal?: AbortSignal): Promise<Job> {
      return unwrap(await client.GET('/api/jobs/{id}', { params: { path: { id } }, signal }));
    },

    async createJob(body: NonNullable<paths['/api/jobs']['post']['requestBody']>['content']['application/json']): Promise<Job> {
      return unwrap(await client.POST('/api/jobs', { body }));
    },

    async listJobItems(
      id: string,
      query: { offset: number; limit: number; reason?: string },
      signal?: AbortSignal,
    ): Promise<JobItem[]> {
      return unwrap(
        await client.GET('/api/jobs/{id}/items', {
          params: { path: { id }, query },
          signal,
        }),
      );
    },

    async getReasonCounts(id: string, signal?: AbortSignal): Promise<ReasonCounts> {
      return unwrap(await client.GET('/api/jobs/{id}/reason-counts', { params: { path: { id } }, signal }));
    },

    async fetchAllJobItems(
      id: string,
      reason: string | undefined,
      options: { signal?: AbortSignal; onProgress?: (loaded: number) => void } = {},
    ): Promise<JobItem[]> {
      const items: JobItem[] = [];
      for (;;) {
        const page = await api.listJobItems(
          id,
          { offset: items.length, limit: MAX_ITEMS_PER_REQUEST, reason },
          options.signal,
        );
        items.push(...page);
        options.onProgress?.(items.length);
        if (page.length < MAX_ITEMS_PER_REQUEST) {
          return items;
        }
      }
    },
  };
  return api;
}

export type Api = ReturnType<typeof createApi>;
