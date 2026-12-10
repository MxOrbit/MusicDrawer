import createClient from 'openapi-fetch';
import { apiErrorFrom } from './errors';
import {
  normalizeDetail,
  normalizeFile,
  type Catalog,
  type RefinementEdit,
  type RefinementFile,
  type ReleaseDetail,
  type ReleaseSummary,
  type SearchKind,
} from './refinement';
import type { components, paths } from './schema';
import type {
  DuplicateGroup,
  DuplicateMatchLevel,
  DuplicatePreview,
  CreateJobRequest,
  Job,
  JobItem,
  ReasonCounts,
  Source,
  SourceConfig,
} from './types';

export const MAX_ITEMS_PER_REQUEST = 500;
export type ViewerFile = components['schemas']['ViewerFile'];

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

    async libraryFiles(directory: string, query: { q?: string; after?: string; limit?: number }, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/library/files', { params: { query: { directory, ...query } }, signal }));
    },

    async listJobs(signal?: AbortSignal): Promise<Job[]> {
      return unwrap(await client.GET('/api/jobs', { signal }));
    },

    async getJob(id: string, signal?: AbortSignal): Promise<Job> {
      return unwrap(await client.GET('/api/jobs/{id}', { params: { path: { id } }, signal }));
    },

    async getJobStats(id: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/stats', { params: { path: { id } }, signal }));
    },

    async cancelJob(id: string): Promise<Job> {
      return unwrap(await client.POST('/api/jobs/{id}/cancel', { params: { path: { id } } }));
    },

    async createJob(body: CreateJobRequest): Promise<Job> {
      return unwrap(await client.POST('/api/jobs', { body }));
    },

    async listJobItems(
      id: string,
      query: { offset: number; limit: number; reason?: string; q?: string },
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

    async backfillSource(id: string): Promise<Job> {
      return unwrap(await client.POST('/api/sources/{id}/backfill', { params: { path: { id } } }));
    },

    async getViewerFile(path: string, signal?: AbortSignal): Promise<ViewerFile> {
      return unwrap(await client.GET('/api/viewer/file', { params: { query: { path } }, signal }));
    },

    viewerAudioUrl(path: string, revision: string): string {
      return viewerUrl('audio', path, revision);
    },

    viewerCoverUrl(path: string, revision: string): string {
      return viewerUrl('cover', path, revision);
    },

    async getRefinementFile(path: string, signal?: AbortSignal): Promise<RefinementFile> {
      return normalizeFile(unwrap(await client.GET('/api/refinement/files', { params: { query: { path } }, signal })));
    },

    /** The URL of the cover embedded in a file. It answers 404 without a cover and 409 for an outdated revision. */
    refinementCoverUrl(path: string, revision: string): string {
      const url = new URL('/api/refinement/cover', baseUrl);
      url.searchParams.set('path', path);
      url.searchParams.set('revision', revision);
      return url.toString();
    },

    async listCatalogs(signal?: AbortSignal): Promise<Catalog[]> {
      return unwrap(await client.GET('/api/refinement/catalogs', { signal }));
    },

    async searchReleases(
      query: { source: Catalog; q: string; kind: SearchKind },
      signal?: AbortSignal,
    ): Promise<ReleaseSummary[]> {
      return unwrap(await client.GET('/api/refinement/releases', { params: { query }, signal }));
    },

    async getRelease(source: Catalog, id: string, signal?: AbortSignal): Promise<ReleaseDetail> {
      return normalizeDetail(
        unwrap(await client.GET('/api/refinement/releases/{source}/{id}', { params: { path: { source, id } }, signal })),
      );
    },

    async createRefinementJob(files: RefinementEdit[]): Promise<Job> {
      return unwrap(await client.POST('/api/refinement/jobs', { body: { files } }));
    },

    async fetchAllJobItems(
      id: string,
      reason: string | undefined,
      options: { q?: string; signal?: AbortSignal; onProgress?: (loaded: number) => void } = {},
    ): Promise<JobItem[]> {
      const items: JobItem[] = [];
      for (;;) {
        const page = await api.listJobItems(
          id,
          { offset: items.length, limit: MAX_ITEMS_PER_REQUEST, reason, q: options.q },
          options.signal,
        );
        options.signal?.throwIfAborted();
        items.push(...page);
        options.onProgress?.(items.length);
        if (page.length < MAX_ITEMS_PER_REQUEST) {
          return items;
        }
      }
    },
  };

  function viewerUrl(kind: 'audio' | 'cover', path: string, revision: string): string {
    const url = new URL(`/api/viewer/${kind}`, baseUrl);
    url.search = new URLSearchParams({ path, revision }).toString();
    return url.toString();
  }

  return api;
}

export type Api = ReturnType<typeof createApi>;
