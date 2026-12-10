import { MAX_ITEMS_PER_REQUEST, type Api } from '../api/client';
import { pairQualifies } from '../features/duplicates/groups';
import {
  normalizeDetail,
  normalizeFile,
  type Catalog,
  type EditableTags,
  type RefinementEdit,
  type RefinementFolder,
  type ReleaseSummary,
  type ApiRefinementFile,
  type ApiReleaseDetail,
} from '../api/refinement';
import { ApiError } from '../api/errors';
import type { DuplicateGroup, Job, JobItem, Source, SourceConfig } from '../api/types';
import { resolveSourceConfig } from '../features/sources/form';

export function makeJob(overrides: Partial<Job> = {}): Job {
  return {
    id: 'job-1',
    kind: 'scan',
    directory: '',
    tagging: { match_mode: 'strict', overwrite: false },
    archive: null,
    duplicates: null,
    group_albums: null,
    archive_albums: null,
    options: { album_template: '{track} - {title}', loose_template: '{artist} - {title}' },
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
  return { path, actual_path: path, status: 'skipped', reason: 'missing_tags', missing: ['title'], media: null, ...overrides };
}

export function makeSource(overrides: Partial<SourceConfig> = {}, id = 'source-1'): Source {
  return { id, revision: 1, config: { directory: 'Inbox', watch: false, schedule: null, action: { kind: 'scan' }, ...overrides } };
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
  /** Immediate children per folder path. */
  folders?: Record<string, RefinementFolder>;
  files?: Record<string, ApiRefinementFile>;
  /** Catalog names as the server reports them. */
  catalogs?: string[];
  /** Search results per query text. */
  releases?: Record<string, ReleaseSummary[]>;
  details?: Record<string, ApiReleaseDetail>;
  jobFailure?: Error;
}

export interface FakeApiState {
  refinement?: FakeRefinementState;
  jobs: Job[];
  items: Record<string, JobItem[]>;
  directories?: Record<string, string[]>;
  createFailure?: Error;
  sources?: Source[];
  sourceSaveFailure?: Error;
  scanFailure?: Error;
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
  const itemRequests: { offset: number; limit: number; reason?: string }[] = [];
  const created: unknown[] = [];
  const reasonCountRequests: string[] = [];
  const sourceRequests: { method: 'create' | 'update' | 'delete' | 'scan'; id?: string; config?: SourceConfig }[] = [];
  const duplicateRequests: { jobId: string; match_level: string; offset: number; limit: number }[] = [];
  const previews: { groupId: string; paths: string[] }[] = [];
  const deletions: { groupId: string; paths: string[]; token: string }[] = [];
  const kept: string[] = [];
  const refinementJobs: RefinementEdit[][] = [];
  const releaseSearches: { source: Catalog; q: string; kind: string }[] = [];
  let previewCount = 0;
  let sources = state.sources ?? [];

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

  function startSourceJob(source: Source): Job {
    const { action, directory } = resolveSourceConfig(source.config);
    const job = makeJob({
      id: `job-${state.jobs.length + 1}`,
      kind: action.kind,
      directory,
      status: 'queued',
      origin: { source_id: source.id, trigger: 'manual' },
      ...(action.kind === 'tag' ? { tagging: action.tagging } : {}),
      ...(action.kind === 'rename' ? { options: action.options } : {}),
      ...(action.kind === 'archive_tracks' ? { archive: action.archive } : {}),
      ...(action.kind === 'group_albums' ? { group_albums: action.group_albums } : {}),
      ...(action.kind === 'archive_albums' ? { archive_albums: action.archive_albums } : {}),
    });
    state.jobs = [job, ...state.jobs];
    return job;
  }

  const api: Api = {
    async listDirectories(path) {
      return { path, directories: state.directories?.[path] ?? [] };
    },
    async listJobs() {
      return state.jobs;
    },
    async getJob(id) {
      const job = state.jobs.find((candidate) => candidate.id === id);
      if (job === undefined) {
        throw new Error('missing job');
      }
      return job;
    },
    async createJob(body) {
      created.push(body);
      if (state.createFailure !== undefined) {
        throw state.createFailure;
      }
      const job = makeJob({
        id: `job-${state.jobs.length + 1}`,
        kind: body.kind,
        directory: body.directory ?? '',
        tagging: body.tagging ?? makeJob().tagging,
        archive: body.archive ?? null,
        duplicates: body.duplicates ?? null,
        group_albums: body.group_albums ?? null,
        archive_albums: body.archive_albums ?? null,
        status: 'queued',
      });
      state.jobs = [job, ...state.jobs];
      return job;
    },
    async listJobItems(id, query) {
      itemRequests.push(query);
      const all = (state.items[id] ?? []).filter((item) => query.reason === undefined || item.reason === query.reason);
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
      if (state.sourceSaveFailure !== undefined) {
        throw state.sourceSaveFailure;
      }
      const source = makeSource(config, `source-${sources.length + 1}`);
      sources = [...sources, source];
      return source;
    },
    async updateSource(id, config) {
      sourceRequests.push({ method: 'update', id, config });
      if (state.sourceSaveFailure !== undefined) {
        throw state.sourceSaveFailure;
      }
      const current = sources.find((candidate) => candidate.id === id);
      if (current === undefined) {
        throw new Error('missing source');
      }
      const updated = { ...current, revision: current.revision + 1, config };
      sources = sources.map((candidate) => (candidate.id === id ? updated : candidate));
      return updated;
    },
    async deleteSource(id) {
      sourceRequests.push({ method: 'delete', id });
      sources = sources.filter((candidate) => candidate.id !== id);
    },
    async scanSource(id) {
      sourceRequests.push({ method: 'scan', id });
      if (state.scanFailure !== undefined) {
        throw state.scanFailure;
      }
      const source = sources.find((candidate) => candidate.id === id);
      if (source === undefined) {
        throw new Error('missing source');
      }
      return startSourceJob(source);
    },
    async getRefinementFolder(path) {
      return state.refinement?.folders?.[path] ?? { directories: [], files: [] };
    },
    async getRefinementFile(path) {
      const file = state.refinement?.files?.[path];
      if (file === undefined) {
        throw new ApiError(404, 'refinement_file_unavailable', 'unavailable');
      }
      return normalizeFile(file);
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
      if (state.refinement?.jobFailure !== undefined) {
        throw state.refinement.jobFailure;
      }
      const job = makeJob({ id: `job-${state.jobs.length + 1}`, kind: 'refine', status: 'queued' });
      state.jobs = [job, ...state.jobs];
      return job;
    },
    async fetchAllJobItems(id, reason, options = {}) {
      const items: JobItem[] = [];
      for (;;) {
        const page = await api.listJobItems(id, { offset: items.length, limit: MAX_ITEMS_PER_REQUEST, reason }, options.signal);
        items.push(...page);
        options.onProgress?.(items.length);
        if (page.length < MAX_ITEMS_PER_REQUEST) {
          return items;
        }
      }
    },
  };

  return { api, itemRequests, created, reasonCountRequests, sourceRequests, duplicateRequests, previews, deletions, kept, refinementJobs, releaseSearches };
}
