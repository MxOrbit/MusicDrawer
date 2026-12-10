import { Buffer } from 'node:buffer';
import { MAX_ITEMS_PER_REQUEST, type Api, type ViewerFile } from '../api/client';
import { ApiError } from '../api/errors';
import {
  normalizeDetail,
  normalizeFile,
  type Catalog,
  type EditableTags,
  type RefinementEdit,
  type ReleaseSummary,
  type ApiRefinementFile,
  type ApiReleaseDetail,
} from '../api/refinement';
import { isJobActive, type DuplicateGroup, type Job, type JobItem, type Source, type SourceAction, type SourceConfig } from '../api/types';
import { pairQualifies } from '../features/duplicates/groups';
import { defaultTaggingOptions, normalizeTagging } from '../features/tagging/options';

export function makeJob(overrides: Partial<Job> = {}): Job {
  return {
    id: 'job-1',
    kind: 'scan',
    directory: '',
    tagging: defaultTaggingOptions(),
    archive: null,
    duplicates: null,
    group_albums: null,
    archive_albums: null,
    options: { album_template: '{track} - {title}', loose_template: '{artist} - {title}' },
    origin: null,
    created_at: Date.UTC(2026, 11, 10, 8, 0, 0),
    status: 'completed',
    reason: null,
    updated: 0,
    unchanged: 0,
    skipped: 0,
    failed: 0,
    missing_tags: 0,
    ...overrides,
  };
}

export function makeItem(index: number, overrides: Partial<JobItem> = {}): JobItem {
  const path = `Inbox/track-${String(index).padStart(4, '0')}.flac`;
  return {
    path,
    actual_path: path,
    status: 'skipped',
    reason: 'missing_tags',
    missing: ['title'],
    updated_fields: [],
    links: [],
    media: null,
    ...overrides,
  };
}

export function makeSource(config: Partial<SourceConfig> = {}, id = 'source-1'): Source {
  return {
    id,
    revision: 1,
    config: {
      directory: config.directory ?? 'Inbox',
      watch: config.watch ?? false,
      grace_seconds: config.grace_seconds ?? 300,
      ...(config.disabled_unconfigured_actions?.length && { disabled_unconfigured_actions: config.disabled_unconfigured_actions }),
      actions: (config.actions ?? []).map((rule) => ({
        action: rule.action.kind === 'tag'
          ? { kind: 'tag', tagging: normalizeTagging(rule.action.tagging) }
          : rule.action,
        enabled: rule.enabled ?? true,
        schedules: (rule.schedules ?? []).map(({ time, timezone }) => ({ time, timezone: timezone ?? 'UTC' })),
        on_discovery: rule.on_discovery ?? false,
        scope: rule.scope ?? 'incremental',
      })),
    },
  };
}

/** A file as the server sends it. Tags it does not know are left out, and unreadable ones are null. */
export function makeRefinementFile(path: string, tags: EditableTags = {}, overrides: Partial<ApiRefinementFile> = {}): ApiRefinementFile {
  return { path, revision: `rev-${path}`, tags, has_cover: false, ...overrides };
}

/** Mirrors the server's validation of a refinement request, which rejects empty values and empty patches. */
function validateRefinementRequest(files: readonly RefinementEdit[]): void {
  const reject = () => new ApiError(400, 'invalid_refinement', 'invalid');
  const paths = new Set(files.map((file) => file.path));
  if (files.length === 0 || paths.size !== files.length) {
    throw reject();
  }
  for (const { set = {}, clear = [] } of files) {
    const values = Object.values(set);
    const sendsBlank = values.some((value) => value === null || value === '' || value === 0);
    if (sendsBlank || (values.length === 0 && clear.length === 0)) {
      throw reject();
    }
  }
}

export interface FakeRefinementState {
  files?: Record<string, ApiRefinementFile>;
  /** Catalog names as the server reports them. */
  catalogs?: string[];
  /** Search results per query text. */
  releases?: Record<string, ReleaseSummary[]>;
  details?: Record<string, ApiReleaseDetail>;
}

export interface FakeApiState {
  refinement?: FakeRefinementState;
  jobs: Job[];
  items: Record<string, JobItem[]>;
  directories?: Record<string, string[]>;
  libraryFiles?: string[];
  createFailure?: Error;
  viewerFiles?: Record<string, ViewerFile>;
  sources?: Source[];
  backfillFailure?: Error;
  /** Duplicate groups per job id. */
  duplicates?: Record<string, DuplicateGroup[]>;
  /** Lyrics files the preview lists for an audio file. */
  lyricsOf?: Record<string, string[]>;
  affectedLinks?: string[];
  /** Fails the next deletion once with this error. */
  deleteFailure?: Error;
  /** Closes the group as conflicting when the failing deletion happens. */
  conflictOnDeleteFailure?: boolean;
}

export function createFakeApi(state: FakeApiState) {
  const itemRequests: { offset: number; limit: number; reason?: string; q?: string }[] = [];
  const libraryRequests: { directory: string; q?: string; after?: string; limit?: number }[] = [];
  const created: unknown[] = [];
  const reasonCountRequests: string[] = [];
  const sourceRequests: { method: 'create' | 'update' | 'delete' | 'scan' | 'backfill'; id?: string; config?: SourceConfig }[] = [];
  const duplicateRequests: { jobId: string; match_level: string; offset: number; limit: number }[] = [];
  const previews: { groupId: string; paths: string[] }[] = [];
  const deletions: { groupId: string; paths: string[]; token: string }[] = [];
  const kept: string[] = [];
  const refinementJobs: RefinementEdit[][] = [];
  const releaseSearches: { source: Catalog; q: string; kind: string }[] = [];
  let previewCount = 0;
  let sources = state.sources ?? [];
  let nextSource = sources.length + 1;
  let nextJob = state.jobs.length + 1;

  function replaceGroup(jobId: string, groupId: string, change: Partial<DuplicateGroup>): DuplicateGroup {
    const groups = state.duplicates?.[jobId] ?? [];
    const current = groups.find((group) => group.id === groupId);
    if (current === undefined) {
      throw new Error('missing group');
    }
    const updated = { ...current, ...change };
    state.duplicates = { ...state.duplicates, [jobId]: groups.map((group) => (group.id === groupId ? updated : group)) };
    return updated;
  }

  function queueJob(options: Partial<Job>): Job {
    while (state.jobs.some((job) => job.id === `job-${nextJob}`)) nextJob += 1;
    const job = makeJob({ ...options, id: `job-${nextJob++}`, status: 'queued' });
    state.jobs = [job, ...state.jobs];
    return job;
  }

  function getSource(id: string): Source {
    const source = sources.find((candidate) => candidate.id === id);
    if (source === undefined) throw new ApiError(404, 'source_not_found', 'Source not found');
    return source;
  }

  function startSourceJob(source: Source, action: SourceAction): Job {
    return queueJob({ ...action, directory: source.config.directory, origin: { source_id: source.id, trigger: 'manual' } });
  }

  function getJob(id: string): Job {
    const job = state.jobs.find((candidate) => candidate.id === id);
    if (job === undefined) throw new ApiError(404, 'job_not_found', 'Job not found');
    return job;
  }

  const api: Api = {
    async listDirectories(path) {
      return { path, directories: state.directories?.[path] ?? [] };
    },
    async libraryFiles(directory, query) {
      libraryRequests.push({ directory, ...query });
      const { q, after, limit = 100 } = query;
      if (!Number.isInteger(limit) || limit < 1 || limit > 200) {
        throw new ApiError(400, 'invalid_page_size', 'Invalid page size');
      }
      const needle = q?.trim().toLowerCase() ?? '';
      const matching = libraryPaths(state).filter((path) => (
        (directory === '' || path.startsWith(`${directory}/`))
        && path.toLowerCase().includes(needle)
        && (after === undefined || compareLibraryPaths(path, after) > 0)
      )).sort(compareLibraryPaths);
      const files = matching.slice(0, limit);
      const has_more = matching.length > files.length;
      return { files, has_more, next_cursor: has_more ? files.at(-1)! : null };
    },
    async listJobs() {
      return state.jobs;
    },
    async getJob(id) {
      return getJob(id);
    },
    async getJobStats(id) {
      const { updated, unchanged, skipped, failed, missing_tags } = getJob(id);
      return {
        started_at: null,
        finished_at: null,
        queued_ms: null,
        duration_ms: null,
        average_file_ms: null,
        timed_files: 0,
        totals: { updated, unchanged, skipped, failed, missing_tags },
        partial_tag_files: 0,
        updated_fields: {},
        remaining_fields: {},
        stages: { read_ms: 0, file_wait_ms: 0, write_ms: 0 },
        providers: [],
        provider_waiting: [],
        work_waiting: [],
        file_waiting: { count: 0, paths: [] },
      };
    },
    async cancelJob(id) {
      const job = getJob(id);
      if (!isJobActive(job)) throw new ApiError(409, 'job_already_finished', 'Job has finished');
      const cancelled: Job = { ...job, status: 'cancelled', reason: null };
      state.jobs = state.jobs.map((candidate) => candidate.id === id ? cancelled : candidate);
      return cancelled;
    },
    async createJob(body) {
      created.push(body);
      if (state.createFailure !== undefined) {
        throw state.createFailure;
      }
      const defaultDiscogs = body.kind === 'tag' && body.tagging == null && state.refinement?.catalogs?.includes('discogs');
      return queueJob({
        kind: body.kind,
        directory: body.directory ?? '',
        tagging: normalizeTagging(body.tagging, defaultDiscogs ? ['discogs'] : []),
        ...(body.options ? { options: body.options } : {}),
        archive: body.archive ?? null,
        duplicates: body.duplicates ?? null,
        group_albums: body.group_albums ?? null,
        archive_albums: body.archive_albums ?? null,
      });
    },
    async listJobItems(id, query) {
      const { q, ...page } = query;
      itemRequests.push(q === undefined ? page : { ...page, q });
      const needle = q?.trim().toLowerCase();
      const all = (state.items[id] ?? []).filter((item) => (
        (query.reason === undefined || item.reason === query.reason)
        && (!needle || [item.path, item.actual_path, item.media?.title, item.media?.artist, item.media?.album]
          .some((value) => value?.toLowerCase().includes(needle)))
      ));
      return all.slice(query.offset, query.offset + query.limit);
    },
    async getReasonCounts(id) {
      reasonCountRequests.push(id);
      const counts: Record<string, number> = {};
      for (const item of state.items[id] ?? []) {
        if (item.reason !== null && item.reason !== undefined) {
          counts[item.reason] = (counts[item.reason] ?? 0) + 1;
        }
      }
      return counts;
    },
    async listDuplicateGroups(id, query) {
      duplicateRequests.push({ jobId: id, ...query });
      const matching = (state.duplicates?.[id] ?? []).filter((group) =>
        group.pairs.some((pair) => pairQualifies(pair, query.match_level)),
      );
      return matching.slice(query.offset, query.offset + query.limit);
    },
    async previewDuplicateDeletion(_id, groupId, paths) {
      previews.push({ groupId, paths });
      previewCount += 1;
      return {
        audio: paths,
        lyrics: paths.flatMap((path) => state.lyricsOf?.[path] ?? []),
        affected_links: state.affectedLinks ?? [],
        token: `token-${previewCount}`,
      };
    },
    async deleteDuplicates(id, groupId, body) {
      deletions.push({ groupId, ...body });
      if (state.deleteFailure !== undefined) {
        const failure = state.deleteFailure;
        state.deleteFailure = undefined;
        if (state.conflictOnDeleteFailure) {
          replaceGroup(id, groupId, { state: 'conflict' });
        }
        throw failure;
      }
      const current = (state.duplicates?.[id] ?? []).find((group) => group.id === groupId);
      state.jobs = state.jobs.map((job) =>
        job.id === id ? { ...job, unchanged: job.unchanged - body.paths.length, updated: job.updated + body.paths.length } : job,
      );
      state.items[id] = (state.items[id] ?? []).map((item) =>
        body.paths.includes(item.path)
          ? { ...item, status: 'updated', actual_path: '', reason: 'duplicate_deleted' }
          : item,
      );
      return replaceGroup(id, groupId, { state: 'resolved', deleted: [...(current?.deleted ?? []), ...body.paths] });
    },
    async keepDuplicates(id, groupId) {
      kept.push(groupId);
      return replaceGroup(id, groupId, { state: 'kept' });
    },
    async listSources() {
      return sources;
    },
    async createSource(config) {
      sourceRequests.push({ method: 'create', config });
      if (sources.some((source) => source.config.directory === config.directory)) {
        throw new ApiError(409, 'source_directory_in_use', 'Folder already has automation');
      }
      while (sources.some((source) => source.id === `source-${nextSource}`)) nextSource += 1;
      const source = makeSource(config, `source-${nextSource++}`);
      sources = [...sources, source];
      return source;
    },
    async updateSource(id, config) {
      sourceRequests.push({ method: 'update', id, config });
      const current = getSource(id);
      if (config.directory !== current.config.directory) {
        throw new ApiError(409, 'source_directory_locked', 'Folder cannot be changed');
      }
      const updated = { ...makeSource(config, id), revision: current.revision + 1 };
      sources = sources.map((candidate) => (candidate.id === id ? updated : candidate));
      return updated;
    },
    async deleteSource(id) {
      sourceRequests.push({ method: 'delete', id });
      getSource(id);
      sources = sources.filter((candidate) => candidate.id !== id);
    },
    async scanSource(id) {
      sourceRequests.push({ method: 'scan', id });
      return startSourceJob(getSource(id), { kind: 'scan' });
    },
    async backfillSource(id) {
      sourceRequests.push({ method: 'backfill', id });
      if (state.backfillFailure !== undefined) throw state.backfillFailure;
      const source = getSource(id);
      const rule = source.config.actions?.find(({ action }) => action.kind === 'tag');
      if (!rule) throw new ApiError(400, 'source_action_unavailable', 'Save settings for this task first');
      return startSourceJob(source, rule.action);
    },
    async getRefinementFile(path) {
      const file = state.refinement?.files?.[path];
      if (file === undefined) {
        throw new ApiError(404, 'refinement_file_unavailable', 'unavailable');
      }
      return normalizeFile(file);
    },
    async getViewerFile(path) {
      const file = state.viewerFiles?.[path];
      if (file === undefined) throw new ApiError(404, 'viewer_file_unavailable', 'File unavailable');
      return file;
    },
    viewerAudioUrl(path, revision) {
      return viewerUrl('audio', path, revision);
    },
    viewerCoverUrl(path, revision) {
      return viewerUrl('cover', path, revision);
    },
    refinementCoverUrl(path, revision) {
      return `http://localhost/api/refinement/cover?path=${encodeURIComponent(path)}&revision=${encodeURIComponent(revision)}`;
    },
    async listCatalogs() {
      return (state.refinement?.catalogs ?? ['musicbrainz']) as Catalog[];
    },
    async searchReleases(query) {
      releaseSearches.push(query);
      return state.refinement?.releases?.[query.q] ?? [];
    },
    async getRelease(source, id) {
      const detail = state.refinement?.details?.[`${source}:${id}`];
      if (detail === undefined) {
        throw new ApiError(404, 'release_not_found', 'missing');
      }
      return normalizeDetail(detail);
    },
    async createRefinementJob(files) {
      refinementJobs.push(files);
      validateRefinementRequest(files);
      return queueJob({ kind: 'refine' });
    },
    async fetchAllJobItems(id, reason, options = {}) {
      const items: JobItem[] = [];
      for (;;) {
        const query = { offset: items.length, limit: MAX_ITEMS_PER_REQUEST, reason, ...(options.q === undefined ? {} : { q: options.q }) };
        const page = await api.listJobItems(id, query, options.signal);
        items.push(...page);
        options.onProgress?.(items.length);
        if (page.length < MAX_ITEMS_PER_REQUEST) {
          return items;
        }
      }
    },
  };

  return { api, itemRequests, libraryRequests, created, reasonCountRequests, sourceRequests, duplicateRequests, previews, deletions, kept, refinementJobs, releaseSearches };
}

function libraryPaths(state: FakeApiState): string[] {
  const paths = state.libraryFiles ?? [
    ...Object.keys(state.refinement?.files ?? {}),
    ...Object.keys(state.viewerFiles ?? {}),
    ...Object.values(state.items).flatMap((items) => items.map((item) => item.actual_path)),
  ];
  return [...new Set(paths)].filter((path) => path !== '');
}

function compareLibraryPaths(left: string, right: string): number {
  const a = left.split('/');
  const b = right.split('/');
  for (let index = 0; index < Math.min(a.length, b.length); index += 1) {
    if (a[index] !== b[index]) return Buffer.compare(Buffer.from(a[index]!), Buffer.from(b[index]!));
  }
  return a.length - b.length;
}

function viewerUrl(kind: 'audio' | 'cover', path: string, revision: string): string {
  const query = new URLSearchParams({ path, revision });
  return `http://localhost/api/viewer/${kind}?${query}`;
}
