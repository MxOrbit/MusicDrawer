import createClient from 'openapi-fetch';
import { apiErrorFrom } from './errors';
import type { paths } from './schema';
import type {
  DuplicateGroup,
  DuplicateMatchLevel,
  DuplicatePreview,
  Job,
  JobItem,
  ReasonCounts,
  Source,
  SourceConfig,
} from './types';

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

    async listDuplicateGroups(
      id: string,
      query: { match_level: DuplicateMatchLevel; offset: number; limit: number },
      signal?: AbortSignal,
    ): Promise<DuplicateGroup[]> {
      return unwrap(await client.GET('/api/jobs/{id}/duplicates', { params: { path: { id }, query }, signal }));
    },

    async previewDuplicateDeletion(id: string, groupId: string, paths: string[]): Promise<DuplicatePreview> {
      return unwrap(
        await client.POST('/api/jobs/{id}/duplicates/{group_id}/preview', {
          params: { path: { id, group_id: groupId } },
          body: { paths },
        }),
      );
    },

    async deleteDuplicates(id: string, groupId: string, body: { paths: string[]; token: string }): Promise<DuplicateGroup> {
      return unwrap(
        await client.POST('/api/jobs/{id}/duplicates/{group_id}/delete', {
          params: { path: { id, group_id: groupId } },
          body,
        }),
      );
    },

    async keepDuplicates(id: string, groupId: string): Promise<DuplicateGroup> {
      return unwrap(
        await client.POST('/api/jobs/{id}/duplicates/{group_id}/keep', {
          params: { path: { id, group_id: groupId } },
        }),
      );
    },

    async listSources(signal?: AbortSignal): Promise<Source[]> {
      return unwrap(await client.GET('/api/sources', { signal }));
    },

    async createSource(body: SourceConfig): Promise<Source> {
      return unwrap(await client.POST('/api/sources', { body }));
    },

    async updateSource(id: string, body: SourceConfig): Promise<Source> {
      return unwrap(await client.PUT('/api/sources/{id}', { params: { path: { id } }, body }));
    },

    async deleteSource(id: string): Promise<void> {
      const result = await client.DELETE('/api/sources/{id}', { params: { path: { id } } });
      if (!result.response.ok) {
        throw apiErrorFrom(result.response.status, result.error);
      }
    },

    async scanSource(id: string): Promise<Job> {
      return unwrap(await client.POST('/api/sources/{id}/scan', { params: { path: { id } } }));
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
