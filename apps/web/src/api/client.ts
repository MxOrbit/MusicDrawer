import createClient from 'openapi-fetch';
import type { CleanupFilters, CleanupRequest } from './cleanup';
import { apiErrorFrom } from './errors';
import type { LibraryDeleteConfirmation, LibraryDeleteScope } from './library';
import { queryFields, type ListQuery } from './query';
import {
  normalizeDetail,
  normalizeFile,
  type Catalog,
  type RefinementFile,
  type ReleaseDetail,
  type ReleaseSummary,
  type SearchKind,
} from './refinement';
import type { components, paths } from './schema';
import type {
  AffectedRuns,
  CancelJob,
  CancelPreview,
  CancelScope,
  CreateJobRequest,
  DuplicateGroup,
  DuplicateMatchLevel,
  DuplicatePreview,
  FileRecord,
  FileScanResult,
  Job,
  JobAttempt,
  JobFile,
  JobFileDetails,
  JobOutcomeCount,
  JobPreferenceResponse,
  JobPreferenceScope,
  ListenerBatch,
  ListenerView,
  QueueNode,
  ReasonCounts,
  RefinementPreview,
  RefinementRequest,
  Schedule,
  SelectionReview,
  Source,
  SourceConfig,
  SourceView,
  TagField,
  TaskRule,
  WorkflowSummary,
} from './types';

export type ViewerFile = components['schemas']['ViewerFile'];

/** A file selection answer. Either every matching ID, or the review of a given selection. */
export interface SelectionResult {
  ids: string[];
  review: SelectionReview | null;
}

/** The identity of a viewed file. The ID pins it across verified moves and blocks same-path replacements. */
export const MAX_PAGE = 500;

export function createApi(baseUrl: string = globalThis.location.origin) {
  const client = createClient<paths>({
    baseUrl,
    fetch: (request) => globalThis.fetch(request),
  });

  function unwrap<T>(result: { data?: T; error?: unknown; response: Response }): T {
    if (result.data === undefined) {
      throw apiErrorFrom(result.response.status, result.error, result.response.headers.get('Retry-After'));
    }
    return result.data;
  }

  const api = {
    async getAlbum(trackId: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/library/albums/{track_id}', {
        params: { path: { track_id: trackId } }, signal, cache: 'no-store',
      }));
    },

    async previewLibraryDeletion(scope: LibraryDeleteScope) {
      return unwrap(await client.POST('/api/library/deletions/preview', { body: scope }));
    },

    async submitLibraryDeletion(body: LibraryDeleteConfirmation): Promise<Job> {
      return unwrap(await client.POST('/api/library/deletions', { body }));
    },

    async listLibraryDeletionItems(jobId: string, query: { offset: number; limit: number }, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/library/deletions/{job_id}/items', {
        params: { path: { job_id: jobId }, query }, signal, cache: 'no-store',
      }));
    },

    async listDirectories(path: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/directories', { params: { query: { path } }, signal }));
    },

    /** Active jobs come first, then the most recent finished ones. */
    async listJobs(query: { offset: number; limit: number }, signal?: AbortSignal): Promise<Job[]> {
      return unwrap(await client.GET('/api/jobs', { params: { query }, signal }));
    },

    async getQueue(signal?: AbortSignal): Promise<QueueNode[]> {
      return unwrap(await client.GET('/api/queue', { signal, cache: 'no-store' }));
    },

    async cancelQueueNode(id: string): Promise<void> {
      const result = await client.POST('/api/queue/{id}/cancel', { params: { path: { id } } });
      if (!result.response.ok) throw apiErrorFrom(result.response.status, result.error);
    },

    async getJob(id: string, signal?: AbortSignal): Promise<Job> {
      return unwrap(await client.GET('/api/jobs/{id}', { params: { path: { id } }, signal, cache: 'no-store' }));
    },

    async getJobStats(id: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/stats', { params: { path: { id } }, signal }));
    },

    async getWorkflowSummary(id: string, signal?: AbortSignal): Promise<WorkflowSummary> {
      return unwrap(await client.GET('/api/jobs/{id}/workflow', { params: { path: { id } }, signal }));
    },

    async getJobAttempts(id: string, signal?: AbortSignal): Promise<JobAttempt[]> {
      return unwrap(await client.GET('/api/jobs/{id}/attempts', { params: { path: { id } }, signal }));
    },

    async getCancelPreview(id: string, scope: CancelScope, signal?: AbortSignal): Promise<CancelPreview> {
      return unwrap(await client.GET('/api/jobs/{id}/cancel-preview', {
        params: { path: { id }, query: { scope } }, signal, cache: 'no-store',
      }));
    },

    async cancelJob(id: string, body: CancelJob): Promise<Job> {
      return unwrap(await client.POST('/api/jobs/{id}/cancel', { params: { path: { id } }, body }));
    },

    async createJob(body: CreateJobRequest): Promise<Job> {
      return unwrap(await client.POST('/api/jobs', { body }));
    },

    async getJobConfiguration(request: JobPreferenceScope, signal?: AbortSignal): Promise<JobPreferenceResponse> {
      return unwrap(await client.POST('/api/jobs/preferences', { body: request, signal, cache: 'no-store' }));
    },

    async listRules(signal?: AbortSignal) {
      return unwrap(await client.GET('/api/rules', { signal, cache: 'no-store' }));
    },

    async getRule(id: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/rules/{id}', { params: { path: { id } }, signal, cache: 'no-store' }));
    },

    async getRuleReferences(id: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/rules/{id}/references', { params: { path: { id } }, signal, cache: 'no-store' }));
    },

    async createRule(body: components['schemas']['CreateRule']) {
      return unwrap(await client.POST('/api/rules', { body }));
    },

    async updateRule(id: string, body: components['schemas']['UpdateRule']): Promise<TaskRule & AffectedRuns> {
      return unwrap(await client.PUT('/api/rules/{id}', { params: { path: { id } }, body }));
    },

    async deleteRule(id: string, version: number): Promise<AffectedRuns> {
      const result = await client.DELETE('/api/rules/{id}', { params: { path: { id }, query: { version } } });
      return result.response.status === 204 ? { affected_runs: [] } : unwrap(result);
    },

    async listCleanupCandidates(id: string, query: CleanupFilters & { offset: number; limit: number }, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/candidates', { params: { path: { id }, query }, signal, cache: 'no-store' }));
    },

    async selectCleanupCandidates(id: string, query: CleanupFilters, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/selection', { params: { path: { id }, query }, signal, cache: 'no-store' }));
    },

    async listCleanupMembers(id: string, candidate: string, query: Pick<CleanupFilters, 'status' | 'reason'> & { offset: number; limit: number }, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/candidates/{candidate}/members', { params: { path: { id, candidate }, query }, signal, cache: 'no-store' }));
    },

    async getCleanupPreview(id: string, candidate: string, memberId: string | undefined, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/candidates/{candidate}/preview', {
        params: { path: { id, candidate }, query: { member_id: memberId } }, signal, cache: 'no-store',
      }));
    },

    async startCleanupOperation(id: string, body: CleanupRequest) {
      return unwrap(await client.POST('/api/jobs/{id}/cleanup/operations', { params: { path: { id } }, body }));
    },

    async listCleanupOperations(id: string, query: { offset: number; limit: number }, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/operations', { params: { path: { id }, query }, signal, cache: 'no-store' }));
    },

    async listCleanupOperationItems(id: string, operation: string, query: { offset: number; limit: number }, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/operations/{operation}/items', {
        params: { path: { id, operation }, query }, signal, cache: 'no-store',
      }));
    },

    async cancelCleanupOperation(id: string, operation: string): Promise<void> {
      const result = await client.POST('/api/jobs/{id}/cleanup/operations/{operation}/cancel', { params: { path: { id, operation } } });
      if (!result.response.ok) throw apiErrorFrom(result.response.status, result.error);
    },

    async getCleanupRecoverySource(id: string, source: string, path: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/recovery/{source}', {
        params: { path: { id, source }, query: { path } }, signal, cache: 'no-store',
      }));
    },

    async inspectCleanupOperation(id: string, operation: string, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/jobs/{id}/cleanup/operations/{operation}/review', {
        params: { path: { id, operation } }, signal, cache: 'no-store',
      }));
    },

    async reviewCleanupOperation(id: string, operation: string): Promise<void> {
      const result = await client.POST('/api/jobs/{id}/cleanup/operations/{operation}/review', { params: { path: { id, operation } } });
      if (!result.response.ok) throw apiErrorFrom(result.response.status, result.error);
    },

    async listDuplicateGroups(
      id: string,
      query: { match_level: DuplicateMatchLevel; timed_out?: boolean; offset: number; limit: number },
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

    async listListeners(signal?: AbortSignal): Promise<ListenerView[]> {
      return unwrap(await client.GET('/api/listeners', { signal, cache: 'no-store' }));
    },

    async listBatches(id: string, query: { offset: number; limit: number }, signal?: AbortSignal): Promise<ListenerBatch[]> {
      return unwrap(await client.GET('/api/listeners/{id}/batches', {
        params: { path: { id }, query }, signal, cache: 'no-store',
      }));
    },

    async listSources(signal?: AbortSignal): Promise<SourceView[]> {
      return unwrap(await client.GET('/api/sources', { signal, cache: 'no-store' }));
    },

    async createSource(body: SourceConfig): Promise<Source> {
      return unwrap(await client.POST('/api/sources', { body }));
    },

    async updateSource(id: string, body: components['schemas']['UpdateSource']): Promise<Source & AffectedRuns> {
      return unwrap(await client.PUT('/api/sources/{id}', { params: { path: { id } }, body }));
    },

    async deleteSource(id: string, revision: number): Promise<AffectedRuns> {
      return unwrap(await client.DELETE('/api/sources/{id}', { params: { path: { id }, query: { revision } } }));
    },

    async runPlanTrigger(id: string, planId: string, triggerId: string, revision: number): Promise<Job> {
      return unwrap(await client.POST('/api/sources/{id}/plans/{plan_id}/triggers/{trigger_id}/run', {
        params: { path: { id, plan_id: planId, trigger_id: triggerId }, query: { revision } },
      }));
    },

    async previewSchedule(body: Schedule, signal?: AbortSignal) {
      return unwrap(await client.POST('/api/sources/preview', { body, signal, cache: 'no-store' }));
    },

    async getViewerFile(fileId: string, signal?: AbortSignal): Promise<ViewerFile> {
      return unwrap(await client.GET('/api/viewer/file', { params: { query: { file_id: fileId } }, signal }));
    },

    viewerAudioUrl(fileId: string, revision: string): string {
      return viewerUrl('audio', fileId, revision);
    },

    viewerCoverUrl(fileId: string, revision: string): string {
      return viewerUrl('cover', fileId, revision);
    },

    async getRefinementFile(fileId: string, signal?: AbortSignal): Promise<RefinementFile> {
      return normalizeFile(unwrap(await client.GET('/api/refinement/files', { params: { query: { file_id: fileId } }, signal })));
    },

    /** The URL of the cover embedded in a file. It answers 404 without a cover and 409 for an outdated revision. */
    refinementCoverUrl(fileId: string, revision: string): string {
      const url = new URL('/api/refinement/cover', baseUrl);
      url.searchParams.set('file_id', fileId);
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
      return unwrap(await client.GET('/api/refinement/releases', { params: { query }, signal, cache: 'no-store' }));
    },

    async searchLyrics(query: { title: string; artist?: string; language?: string }, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/refinement/lyrics', { params: { query }, signal, cache: 'no-store' }));
    },

    async queueLyrics(body: { file_id: string; revision: string; title: string; artist: string; language?: string }): Promise<Job> {
      return unwrap(await client.POST('/api/refinement/lyrics/jobs', { body }));
    },

    async getReleaseLyrics(source: Catalog, id: string, query: {
      file_id: string;
      revision: string;
      track_index: number;
    }, signal?: AbortSignal): Promise<string | null> {
      return unwrap(await client.GET('/api/refinement/releases/{source}/{id}/lyrics', {
        params: { path: { source, id }, query }, signal, cache: 'no-store',
      }));
    },

    async getRelease(source: Catalog, id: string, preferCache = true, signal?: AbortSignal): Promise<ReleaseDetail> {
      const query = { prefer_cache: preferCache };
      return normalizeDetail(
        unwrap(await client.GET('/api/refinement/releases/{source}/{id}', { params: { path: { source, id }, query }, signal, cache: 'no-store' })),
      );
    },

    /** The front cover the catalog has for a release, or null when it has none (404). */
    async getReleaseCover(source: Catalog, id: string, signal?: AbortSignal): Promise<Blob | null> {
      const result = await client.GET('/api/refinement/releases/{source}/{id}/cover', {
        params: { path: { source, id } }, parseAs: 'blob', signal, cache: 'no-store',
      });
      if (result.response.status === 404) return null;
      return unwrap(result);
    },

    /**
     * Replaces the locked fields of one file and answers the locks now stored. `expected` is the set the user saw.
     * The server refuses with 409 `refinement_changed` when the file or its locks changed since.
     */
    async updateTagLocks(body: { file_id: string; revision: string; expected: TagField[]; locked_fields: TagField[] }): Promise<TagField[]> {
      return unwrap(await client.POST('/api/refinement/locks', { body }));
    },

    async listLibraryFiles(query: ListQuery, offset: number, limit: number, signal?: AbortSignal): Promise<FileRecord[]> {
      return unwrap(await client.GET('/api/library/files', { params: { query: { ...queryFields(query), offset, limit } }, signal }));
    },

    async getMissingTagCounts(query: ListQuery, signal?: AbortSignal) {
      return unwrap(await client.GET('/api/library/missing-counts', { params: { query: queryFields(query) }, signal }));
    },

    /**
     * Scans one file right away and answers what changed. No job is created. Errors are
     * `invalid_query` (400), `viewer_file_unavailable` (404, no known entry or the file is absent or
     * unsafe), and `source_file_changed` or `file_busy` (409).
     */
    async scanFile(path: string, signal?: AbortSignal): Promise<FileScanResult> {
      return unwrap(await client.POST('/api/library/scan-file', { body: { path }, signal }));
    },

    /** Looks files up by ID. Unknown IDs are left out of the answer. */
    async lookupFiles(ids: readonly string[], signal?: AbortSignal): Promise<FileRecord[]> {
      const records: FileRecord[] = [];
      for (let start = 0; start < ids.length; start += MAX_PAGE) {
        signal?.throwIfAborted();
        const body = { ids: ids.slice(start, start + MAX_PAGE) };
        records.push(...unwrap(await client.POST('/api/library/records', { body, signal })));
      }
      return records;
    },

    /**
     * Looks up the rows of one job by stable file ID in a single request. Each row keeps the current
     * file and what the run recorded. Unknown IDs are left out and the rows keep the job's order.
     */
    async lookupJobFiles(jobId: string, ids: readonly string[], signal?: AbortSignal): Promise<JobFile[]> {
      return unwrap(await client.POST('/api/jobs/{id}/records', { params: { path: { id: jobId } }, body: { ids: [...ids] }, signal }));
    },

    /** With `selectedIds`, answers the review of that selection and returns no IDs. */
    async selectLibraryFiles(query: ListQuery, selectedIds?: readonly string[], signal?: AbortSignal): Promise<SelectionResult> {
      const body = { ...queryFields(query), ...(selectedIds && { selected_ids: [...selectedIds] }) };
      const snapshot = unwrap(await client.POST('/api/library/selection', { body, signal }));
      return { ids: snapshot.ids, review: snapshot.review ?? null };
    },

    async listJobFiles(jobId: string, query: ListQuery, offset: number, limit: number, signal?: AbortSignal): Promise<JobFile[]> {
      return unwrap(
        await client.GET('/api/jobs/{id}/items', { params: { path: { id: jobId }, query: { ...queryFields(query), offset, limit } }, signal }),
      );
    },

    async listJobDiagnostics(id: string, query: ListQuery, offset: number, limit: number, signal?: AbortSignal) {
      const response = await client.GET('/api/jobs/{id}/diagnostics', {
        params: { path: { id }, query: { ...queryFields(query), offset, limit } },
        signal,
        cache: 'no-store',
      });
      const rows = unwrap(response);
      const snapshot = response.response.headers.get('X-Diagnostics-Snapshot');
      if (snapshot == null) throw new Error('Missing diagnostics snapshot');
      return { rows, snapshot };
    },

    async validateRetrySelection(id: string, ids: readonly string[], signal?: AbortSignal): Promise<{ ids: string[] }> {
      return unwrap(await client.POST('/api/jobs/{id}/retry-selection', {
        params: { path: { id } },
        body: { ids: [...ids] },
        signal,
      }));
    },

    /** Why one result of a job came out as it did. The row is the `id` of the job file. */
    async inspectArchive(id: string, rowId: string, signal?: AbortSignal) {
      const result = await client.GET('/api/jobs/{id}/items/{row_id}/archive-review', {
        params: { path: { id, row_id: rowId } }, signal, cache: 'no-store',
      });
      return result.response.status === 204 ? null : unwrap(result);
    },

    async confirmArchive(id: string, rowId: string, body: components['schemas']['ArchiveReview']) {
      const result = await client.POST('/api/jobs/{id}/items/{row_id}/archive-review', {
        params: { path: { id, row_id: rowId } }, body,
      });
      if (!result.response.ok) throw apiErrorFrom(result.response.status, result.error);
    },

    async getJobFileDetails(jobId: string, rowId: string, signal?: AbortSignal): Promise<JobFileDetails> {
      return unwrap(
        await client.GET('/api/jobs/{id}/items/{row_id}/details', { params: { path: { id: jobId, row_id: rowId } }, signal }),
      );
    },

    async selectJobFiles(jobId: string, query: ListQuery, selectedIds?: readonly string[], signal?: AbortSignal): Promise<SelectionResult> {
      const body = { ...queryFields(query), ...(selectedIds && { selected_ids: [...selectedIds] }) };
      const snapshot = unwrap(await client.POST('/api/jobs/{id}/selection', { params: { path: { id: jobId } }, body, signal }));
      return { ids: snapshot.ids, review: snapshot.review ?? null };
    },

    async previewRefinement(body: RefinementRequest, signal?: AbortSignal): Promise<RefinementPreview> {
      return unwrap(await client.POST('/api/refinement/preview', { body, signal }));
    },

    async confirmRefinement(confirmationId: string, rememberConfiguration?: boolean): Promise<Job> {
      const body = { confirmation_id: confirmationId, remember_configuration: rememberConfiguration };
      return unwrap(await client.POST('/api/refinement/jobs', { body }));
    },

    async resumeJob(id: string): Promise<Job> {
      return unwrap(await client.POST('/api/jobs/{id}/resume', { params: { path: { id } } }));
    },

    /** How many results of a job each outcome covers. Outcomes without a result are left out. */
    async getJobOutcomes(id: string, signal?: AbortSignal): Promise<JobOutcomeCount[]> {
      return unwrap(await client.GET('/api/jobs/{id}/outcomes', { params: { path: { id } }, signal }));
    },

    async getReasonCounts(id: string, signal?: AbortSignal, query?: ListQuery): Promise<ReasonCounts> {
      return unwrap(await client.GET('/api/jobs/{id}/reason-counts', {
        params: { path: { id }, query: query && queryFields(query) }, signal,
      }));
    },
  };

  function viewerUrl(kind: 'audio' | 'cover', fileId: string, revision: string): string {
    const url = new URL(`/api/viewer/${kind}`, baseUrl);
    url.search = new URLSearchParams({ file_id: fileId, revision }).toString();
    return url.toString();
  }

  return api;
}

export type Api = ReturnType<typeof createApi>;
