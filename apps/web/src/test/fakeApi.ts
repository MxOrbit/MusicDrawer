import { Buffer } from 'node:buffer';
import type { Api, ViewerFile } from '../api/client';
import { NUMERIC_FILTER_FIELDS, type ListQuery, type MissingTag } from '../api/query';
import { ApiError } from '../api/errors';
import {
  normalizeDetail,
  normalizeFile,
  type ApiRefinementFile,
  type ApiReleaseDetail,
  type Catalog,
  type EditField,
  type EditableTags,
  type ReleaseSummary,
} from '../api/refinement';
import {
  isJobActive,
  type CreateJobRequest,
  type DuplicateGroup,
  type FileRecord,
  type FileResult,
  type FileScanResult,
  type Job,
  type JobAttempt,
  type JobFile,
  type JobFileDetails,
  type JobKind,
  type JobOutcome,
  type ListenerView,
  type ListenerBatch,
  type QueueNode,
  type ReasonCounts,
  type MediaSummary,
  type RefinementPreview,
  type RefinementRequest,
  type SelectionReview,
  type Source,
  type SourceConfig,
  type JobPreferenceScope,
  type ManualJobConfig,
  type TaskRule,
  type WorkflowSummary,
} from '../api/types';
import { isUnresolvedTimeout, pairQualifies } from '../features/duplicates/groups';
import { resultReasons } from '../features/jobs/labels';
import { JOB_OUTCOMES } from '../features/jobs/outcomes';
import { cleanupCategories, DEFAULT_GRACE_HOURS } from '../features/cleanup/options';
import { commonDirectory } from '../features/library/paths';
import { defaultTaggingOptions, normalizeTagging } from '../features/tagging/options';

/** The result type the server records for a result. Organizers report missing input tags, a tag job reports an empty answer. */
export function deriveOutcome(result: Omit<FileResult, 'outcome'>, kind?: JobKind): JobOutcome {
  if (result.reason === 'archive_dependency_failed') return 'blocked';
  if (result.reason === 'recovery_unavailable') return 'needs_review';
  if (kind === 'scan' && result.observation) return result.observation;
  if (result.status === 'failed' || result.status === 'updated') return result.status;
  if (kind !== 'tag' && result.reason === 'missing_tags') return 'missing_tags';
  if (result.reason === 'tag_no_data' || result.reason === 'no_match') return 'no_data';
  if (kind === 'tag' && result.status === 'unchanged' && result.missing.length > 0) return 'no_data';
  return result.status;
}

export function makeJob(overrides: Partial<Job> = {}): Job {
  const state = overrides.state ?? 'finished';
  return {
    id: 'job-1',
    kind: 'scan',
    directory: '',
    tagging: defaultTaggingOptions(),
    archive_music: null,
    duplicates: null,
    origin: null,
    trigger: 'manual',
    can_resume: false,
    revision: 1,
    created_at: Date.UTC(2026, 11, 10, 8, 0, 0),
    state,
    result: state === 'finished' ? 'succeeded' : null,
    reminders: { needs_review: 0, related_incomplete: 0 },
    retry: null,
    wait: null,
    stages: [],
    reason: null,
    updated: 0,
    unchanged: 0,
    skipped: 0,
    failed: 0,
    missing_tags: 0,
    ...overrides,
  };
}

export function makeQueueNode(job: Job, overrides: Partial<QueueNode> = {}): QueueNode {
  const state = overrides.state ?? job.state;
  return {
    id: job.id,
    job_id: job.id,
    kind: job.kind,
    state,
    result: state === job.state ? job.result : null,
    reminders: job.reminders,
    retry: job.retry,
    wait: job.wait,
    stages: job.stages,
    deletion: false,
    cleanup_operation: false,
    blockers: [],
    provider_waiting: [],
    file_waiting: 0,
    work_waiting: [],
    ...overrides,
  };
}

/** A file of the library as the server records it. The ID follows the index, so tests can name it. */
export function makeFile(index: number, overrides: Partial<FileRecord> = {}): FileRecord {
  const path = overrides.path ?? `Inbox/track-${String(index).padStart(4, '0')}.flac`;
  return {
    id: `file-${index}`,
    path,
    revision: 1,
    availability: 'available',
    media: { title: `Track ${index}`, artist: 'Artist', album: 'Album', track: index, has_cover: false },
    ...overrides,
  };
}

/** A result row of a job. `current` is the file as it is now, and `result` is what the run recorded. */
export function makeJobFile(index: number, overrides: Partial<JobFile> = {}, result: Partial<JobFile['result']> = {}): JobFile {
  const current = overrides.current === undefined ? makeFile(index) : overrides.current;
  const path = current?.path ?? `Inbox/track-${String(index).padStart(4, '0')}.flac`;
  const recorded = {
    path,
    actual_path: path,
    status: 'skipped' as const,
    reason: 'missing_tags',
    missing: ['title'],
    updated_fields: [],
    links: [],
    replaced_file_id: null,
    observation: null,
    ...result,
  };
  return {
    id: `row-${index}`,
    file_id: current?.id ?? null,
    current,
    result: { ...recorded, outcome: result.outcome ?? deriveOutcome(recorded) },
    ...overrides,
  };
}

/**
 * A recorded result in the compact form older tests use: the path the file had, where it is now and
 * what the run said. The fake API turns it into a job row that points at the current file.
 */
export interface FakeItem extends Omit<FileResult, 'observation' | 'replaced_file_id' | 'outcome'> {
  outcome?: FileResult['outcome'];
  media: MediaSummary | null;
  observation?: FileResult['observation'];
  replaced_file_id?: FileResult['replaced_file_id'];
}

export function makeItem(index: number, overrides: Partial<FakeItem> = {}): FakeItem {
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
      enabled: config.enabled ?? true,
      grace_seconds: config.grace_seconds ?? 300,
      ignore: config.ignore ?? [],
      plans: config.plans ?? [],
    },
  };
}

/** The ID the fake gives a file that tests only name by its path. */
export function pathId(path: string): string {
  return `file-${path}`;
}

export interface FakeRefinementState {
  /** Files for the tag editor, keyed by file ID or by path. */
  files?: Record<string, ApiRefinementFile>;
  /** Catalog names as the server reports them. */
  catalogs?: string[];
  /** Search results per query text. */
  releases?: Record<string, ReleaseSummary[]>;
  details?: Record<string, ApiReleaseDetail>;
}

/** What a single-file scan answers for a path. A function runs when the scan starts and can wait for an abort. */
export type FakeScanOutcome = FileScanResult | Error | ((signal?: AbortSignal) => Promise<FileScanResult>);

export interface FakeApiState {
  /** Answers of single-file scans by path. A path with no entry answers `unchanged` for a listed file and 404 otherwise. */
  scans?: Record<string, FakeScanOutcome>;
  /** What the server says about one result, by `jobId/rowKey`. A result without an entry has nothing recorded. */
  fileDetails?: Record<string, JobFileDetails | Error>;
  /** Errors the viewer answers for a file ID. */
  viewerFailures?: Record<string, Error>;
  refinement?: FakeRefinementState;
  /** Saved configurations in acceptance order, oldest first. */
  jobConfigurations?: readonly { directory: string; config: ManualJobConfig }[];
  jobConfigurationFailure?: Error;
  rules?: TaskRule[];
  jobs: Job[];
  workflows?: Record<string, WorkflowSummary>;
  attempts?: Record<string, JobAttempt[]>;
  queue?: QueueNode[] | ((jobs: Job[]) => QueueNode[]);
  cancelQueuedDeletion?: (id: string) => void;
  /** Results of each job. Compact items and full job rows can be mixed. */
  items: Record<string, (FakeItem | JobFile)[]>;
  /** Additional server aggregates, which have no one-to-one row counterpart. */
  reasonCounts?: Record<string, ReasonCounts>;
  directories?: Record<string, string[]>;
  /** Files of the library. Without it the library holds every file the other state mentions. */
  files?: FileRecord[];
  /** Verified albums keyed by the origin track ID. */
  libraryAlbums?: Record<string, Awaited<ReturnType<Api['getAlbum']>>>;
  /** Paths of library files that tests only name by path. They get a generated ID. */
  libraryFiles?: string[];
  createFailure?: Error;
  /** Files for the viewer, keyed by file ID or by path. */
  viewerFiles?: Record<string, ViewerFile>;
  sources?: Source[];
  listeners?: ListenerView[];
  batches?: ListenerBatch[];
  /** Fails the next resume once with this error. */
  resumeFailure?: Error;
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

export interface DetailRequest {
  jobId: string;
  rowId: string;
}

export interface ListRequest {
  jobId: string | null;
  query: ListQuery;
  offset: number;
  limit: number;
  /** The search text and the outcome reason, repeated at the top for short assertions. */
  q?: string;
  reason?: string;
}

export interface SelectionRequest {
  jobId: string | null;
  query: ListQuery;
  selectedIds: readonly string[] | undefined;
}

const isCompact = (item: FakeItem | JobFile): item is FakeItem => !('result' in item);

function isListed(record: FileRecord): boolean {
  return record.availability === 'available' || record.availability === 'unreadable';
}

function mediaText(record: FileRecord | null | undefined, field: string): string {
  const value = (record?.media as Record<string, unknown> | null | undefined)?.[field];
  return value === null || value === undefined ? '' : String(value);
}

function isMissing(record: FileRecord | null, field: MissingTag): boolean {
  if (record?.availability !== 'available' || !record.media) return false;
  if (field === 'artwork') return !record.media.has_cover;
  if (field === 'lyrics') return !record.media.lyrics_unknown && !record.media.lyrics_bytes;
  return !record.media[field]?.trim();
}

function matchesQuery(query: ListQuery, record: FileRecord | null, extra: readonly string[]): boolean {
  if (query.missing && !isMissing(record, query.missing)) return false;
  const needle = query.q.trim().toLowerCase();
  if (needle !== '') {
    const haystack = [record?.path, ...extra, ...['title', 'artist', 'album', 'album_artist'].map((field) => mediaText(record, field))];
    if (!haystack.some((value) => value?.toLowerCase().includes(needle))) return false;
  }
  return query.conditions.every(({ field, value }) =>
    NUMERIC_FILTER_FIELDS.includes(field)
      ? Number(mediaText(record, field)) === Number(value)
      : mediaText(record, field).toLowerCase() === value.toLowerCase(),
  );
}

function inDirectory(path: string, directory: string | undefined): boolean {
  return directory === undefined || directory === '' || path.startsWith(`${directory}/`);
}

/** Without outcomes the server hides unchanged results. An empty list matches none. */
function matchesOutcome(query: ListQuery, result: FileResult, kind: JobKind): boolean {
  const outcomes = query.outcomes ?? JOB_OUTCOMES.filter((outcome) => outcome !== 'unchanged');
  const missing = kind === 'archive_music' && result.missing.length > 0;
  if (!outcomes.includes(result.outcome) && !(missing && outcomes.includes('missing_tags'))) return false;
  if (missing && query.reason === 'missing_tags') return true;
  return query.reason === undefined || resultReasons(result).includes(query.reason);
}

export function createFakeApi(state: FakeApiState) {
  const itemRequests: ListRequest[] = [];
  const libraryRequests: ListRequest[] = [];
  const selectionRequests: SelectionRequest[] = [];
  const lookupRequests: string[][] = [];
  const jobLookupRequests: { jobId: string; ids: string[] }[] = [];
  const created: unknown[] = [];
  const configurationRequests: JobPreferenceScope[] = [];
  const configurations = new Map<JobKind, Map<string, ManualJobConfig>>();
  const rules = [...(state.rules ?? [])];
  for (const { directory, config } of state.jobConfigurations ?? []) saveConfiguration(directory, config);
  const reasonCountRequests: string[] = [];
  const outcomeRequests: string[] = [];
  const detailRequests: DetailRequest[] = [];
  const sourceRequests: {
    method: 'create' | 'update' | 'delete' | 'run';
    id?: string;
    config?: SourceConfig;
    planId?: string;
    triggerId?: string;
  }[] = [];
  const duplicateRequests: { jobId: string; match_level: string; timed_out?: boolean; offset: number; limit: number }[] = [];
  const previews: { groupId: string; paths: string[] }[] = [];
  const deletions: { groupId: string; paths: string[]; token: string }[] = [];
  const kept: string[] = [];
  const refinementPreviews: RefinementRequest[] = [];
  /** The reviewed requests that were confirmed, in order. */
  const refinementJobs: RefinementRequest[] = [];
  const scanned: string[] = [];
  const resumed: string[] = [];
  const cancelled: string[] = [];
  const releaseSearches: { source: Catalog; q: string; kind: string }[] = [];
  const confirmations = new Map<string, { request: RefinementRequest; targets: string[]; job: Job | null }>();
  /** Files a duplicate deletion removed. They stay in job results as deleted files. */
  const removedPaths = new Set<string>();
  let previewCount = 0;
  let sources = state.sources ?? [];
  let nextSource = sources.length + 1;
  let nextJob = state.jobs.length + 1;

  /** Every file the library knows, by path. Explicit records win over files that tests only name by path. */
  function inventory(): FileRecord[] {
    const byPath = new Map<string, FileRecord>();
    const addPath = (path: string, media: MediaSummary | null = null) => {
      if (path !== '' && !byPath.has(path)) byPath.set(path, { id: pathId(path), path, revision: 1, availability: 'available', media });
    };
    for (const record of state.files ?? []) byPath.set(record.path, record);
    for (const path of state.libraryFiles ?? []) addPath(path);
    if (state.libraryFiles === undefined) {
      for (const [key, file] of Object.entries(state.refinement?.files ?? {})) {
        addPath(file.path ?? key, { ...file.tags, has_cover: file.has_cover });
      }
      for (const file of Object.values(state.viewerFiles ?? {})) addPath(file.path, file.media);
      for (const items of Object.values(state.items)) {
        for (const item of items) {
          if (isCompact(item)) addPath(item.actual_path === '' ? item.path : item.actual_path, item.media);
          else if (item.current) byPath.set(item.current.path, item.current);
        }
      }
    }
    return [...byPath.values()].map((record) =>
      removedPaths.has(record.path) ? { ...record, availability: 'removed' as const } : record,
    );
  }

  function recordById(id: string): FileRecord | undefined {
    return inventory().find((record) => record.id === id);
  }

  function jobRows(jobId: string): JobFile[] {
    const files = inventory();
    return (state.items[jobId] ?? []).map((item, index): JobFile => {
      if (!isCompact(item)) return item;
      const { media: _media, outcome, ...result } = item;
      const current = files.find((record) => record.path === (item.actual_path === '' ? item.path : item.actual_path)) ?? null;
      return {
        id: `row-${index}`,
        file_id: current?.id ?? null,
        current,
        result: {
          observation: null,
          replaced_file_id: null,
          ...result,
          outcome: outcome ?? deriveOutcome({ observation: null, ...result }, state.jobs.find((job) => job.id === jobId)?.kind),
        },
      };
    });
  }

  function selectableIds(rows: readonly { current?: FileRecord | null; file_id?: string | null }[]): string[] {
    return rows.flatMap((row) => (row.file_id && row.current && isListed(row.current) ? [row.file_id] : []));
  }

  function saveConfiguration(directory: string, config: ManualJobConfig) {
    const byDirectory = configurations.get(config.kind) ?? new Map<string, ManualJobConfig>();
    // Reinsert an updated directory at the end, just as a new acceptance gets a new queue position.
    byDirectory.delete(directory);
    byDirectory.set(directory, structuredClone(config));
    configurations.set(config.kind, byDirectory);
  }

  function configurationDirectory(kind: JobKind, directory: string, selection: JobPreferenceScope['selection']) {
    if (!selection) return directory;
    let ids: string[];
    if (selection.mode === 'missing_tags') {
      const source = state.jobs.find((job) => job.id === selection.job_id);
      if (kind !== 'tag' || source?.kind !== 'archive_music' || source.state !== 'finished'
        || source.missing_tags === 0 || (directory !== '' && directory !== source.directory)) {
        throw new ApiError(400, 'invalid_selection', 'Selection is not valid');
      }
      ids = selectableIds(jobRows(source.id).filter(({ result }) => result.missing.length > 0 || result.reason === 'missing_tags'));
    } else {
      ids = selection.ids;
      if (!ids.length || new Set(ids).size !== ids.length) {
        throw new ApiError(400, 'invalid_selection', 'Selection is not valid');
      }
    }
    const paths = ids.map((id) => {
      const record = recordById(id);
      if (!record || !isListed(record) || !inDirectory(record.path, directory)) {
        throw new ApiError(409, 'selection_changed', 'Selection changed');
      }
      return record.path;
    });
    if (!paths.length) throw new ApiError(409, 'selection_changed', 'Selection changed');
    return commonDirectory(paths);
  }

  function manualConfiguration(body: CreateJobRequest, tagging: NonNullable<Job['tagging']>): ManualJobConfig {
    switch (body.kind) {
      case 'scan': return { kind: 'scan' };
      case 'tag': return { kind: 'tag', tagging };
      case 'find_duplicates':
        return { kind: 'find_duplicates', duplicates: { include_weak: body.duplicates?.include_weak ?? false } };
      case 'cleanup_scan': {
        const cleanup = body.cleanup_scan;
        const autoClean = cleanupCategories(cleanup?.auto_clean ?? []);
        return {
          kind: 'cleanup_scan',
          cleanup_scan: {
            categories: cleanupCategories(cleanup?.categories),
            ...(autoClean.length ? { auto_clean: autoClean, grace_hours: cleanup?.grace_hours ?? DEFAULT_GRACE_HOURS } : {}),
            ...(cleanup?.force_invalid_symlinks ? { force_invalid_symlinks: true } : {}),
          },
        };
      }
      case 'archive_music': {
        if (!body.archive_music) throw new ApiError(400, 'invalid_job', 'Archive configuration is required');
        const archive = body.archive_music;
        const mode = body.selection ? 'scan' : archive.mode ?? 'scan';
        const includeExtras = mode === 'scan' && !body.selection && archive.include_target_extras
          && [archive.albums, archive.tracks].some((rule) => rule?.destination != null && rule.destination !== (body.directory ?? ''));
        return { kind: 'archive_music', archive_music: { ...archive, mode, include_target_extras: Boolean(includeExtras) } };
      }
    }
  }

  function libraryMatches(query: ListQuery): FileRecord[] {
    return inventory()
      .filter((record) => isListed(record) && inDirectory(record.path, query.directory) && matchesQuery(query, record, []))
      .sort((left, right) => comparePaths(left.path, right.path));
  }

  function jobMatches(jobId: string, query: ListQuery): JobFile[] {
    const { kind } = getJob(jobId);
    return jobRows(jobId).filter(
      (row) =>
        matchesOutcome(query, row.result, kind) &&
        matchesQuery(query, row.current ?? null, [row.result.path, row.result.actual_path]),
    );
  }

  function review(matchingIds: readonly string[], selectedIds: readonly string[]): SelectionReview {
    const matching = new Set(matchingIds);
    const known = new Map(inventory().map((record) => [record.id, record]));
    const selected = new Set(selectedIds);
    const gone: string[] = [];
    const hidden: string[] = [];
    for (const id of selected) {
      const record = known.get(id);
      if (record === undefined || !isListed(record)) gone.push(id);
      else if (!matching.has(id)) hidden.push(id);
    }
    return {
      total: selected.size,
      hidden: hidden.length,
      ...(matching.size > 0 && selected.size - hidden.length - gone.length === matching.size
        ? { hidden_ids: hidden }
        : {}),
      unavailable: gone.length,
      unavailable_ids: gone,
      matching: matching.size,
    };
  }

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
    const job = makeJob({ ...options, id: `job-${nextJob++}`, state: 'queued' });
    state.jobs = [job, ...state.jobs];
    return job;
  }

  function getSource(id: string): Source {
    const source = sources.find((candidate) => candidate.id === id);
    if (source === undefined) throw new ApiError(404, 'source_not_found', 'Source not found');
    return source;
  }

  function getJob(id: string): Job {
    const job = state.jobs.find((candidate) => candidate.id === id)
      ?? Object.values(state.workflows ?? {}).flatMap(({ steps }) => steps).find(({ job }) => job.id === id)?.job;
    if (job === undefined) throw new ApiError(404, 'job_not_found', 'Job not found');
    return job;
  }

  const locks = new Map<string, ApiRefinementFile['locked_fields']>();

  function editorFile(fileId: string): ApiRefinementFile {
    const files = state.refinement?.files ?? {};
    const byId = Object.values(files).find((file) => file.file_id === fileId) ?? files[fileId];
    const record = recordById(fileId);
    const found = byId ?? (record === undefined ? undefined : files[record.path]);
    if (found === undefined) throw new ApiError(404, 'refinement_file_unavailable', 'unavailable');
    return { ...found, file_id: fileId, locked_fields: locks.get(fileId) ?? found.locked_fields };
  }

  function validPatch(patch: Extract<RefinementRequest, { kind: 'single_file' }>['patch']): boolean {
    const set = Object.values(patch.set ?? {}).filter((value) => value !== null && value !== undefined);
    const blank = set.some((value) => value === '' || value === 0);
    return !blank && (set.length > 0 || (patch.clear ?? []).length > 0 || patch.cover != null || !!patch.lyric_edits?.length);
  }

  function touchedFields(patch: { set?: EditableTags; clear?: EditField[] }): EditField[] {
    const set = Object.entries(patch.set ?? {}).flatMap(([field, value]) => (value === null || value === undefined ? [] : [field as EditField]));
    return [...new Set([...set, ...(patch.clear ?? [])])];
  }

  /** The fields a release request writes to each file, by file ID. */
  function releasePatches(request: Extract<RefinementRequest, { kind: 'release' }>): Map<string, EditField[]> {
    const detail = state.refinement?.details?.[`${request.release.source}:${request.release.id}`];
    if (detail === undefined) throw new ApiError(404, 'release_not_found', 'missing');
    if (detail.revision !== request.release.revision) throw new ApiError(409, 'refinement_release_changed', 'changed');
    const common: EditField[] = ['album', 'album_artist', 'date', 'release_id'];
    const matched = new Map(request.matches.map((match) => [match.file_id, match.track_index]));
    const patches = new Map<string, EditField[]>();
    for (const id of request.file_ids) {
      const track = matched.get(id);
      if (track === undefined && request.scope === 'matched') continue;
      patches.set(id, request.fields.filter((field) => common.includes(field) || track !== undefined));
    }
    return patches;
  }

  function preview(request: RefinementRequest): RefinementPreview {
    const reject = () => new ApiError(400, 'invalid_refinement', 'invalid');
    const ids = request.kind === 'single_file' ? [request.file_id] : request.file_ids;
    if (ids.length === 0 || new Set(ids).size !== ids.length) throw reject();
    let touched: Map<string, EditField[]>;
    if (request.kind === 'release') {
      if (request.fields.length === 0) throw reject();
      touched = releasePatches(request);
    } else {
      if (!validPatch(request.patch)) throw reject();
      touched = new Map(ids.map((id) => [id, touchedFields(request.patch)]));
    }
    if (request.kind === 'single_file') {
      if (editorFile(request.file_id).revision !== request.revision) throw new ApiError(409, 'refinement_changed', 'changed');
    }
    const files = new Map(inventory().map((record) => [record.id, record]));
    const unavailable = ids.filter((id) => files.get(id)?.availability !== 'available');
    if (request.kind === 'single_file' && unavailable.length > 0) throw new ApiError(404, 'refinement_file_unavailable', 'unavailable');
    const targets = [...touched.keys()].filter((id) => !unavailable.includes(id));
    const counts = new Map<EditField, { count: number; replaced: number }>();
    for (const id of targets) {
      for (const field of touched.get(id) ?? []) {
        const entry = counts.get(field) ?? { count: 0, replaced: 0 };
        entry.count += 1;
        if (mediaText(files.get(id), field) !== '') entry.replaced += 1;
        counts.set(field, entry);
      }
    }
    previewCount += 1;
    const confirmation = targets.length === 0 ? null : `00000000-0000-4000-8000-${String(previewCount).padStart(12, '0')}`;
    if (confirmation !== null) confirmations.set(confirmation, { request, targets, job: null });
    return {
      confirmation_id: confirmation,
      selected_count: ids.length,
      target_count: targets.length,
      matched_count: request.kind === 'release' ? request.matches.length : 0,
      unavailable_file_ids: unavailable,
      field_counts: [...counts].map(([field, { count, replaced }]) => ({ field, count, replaced_count: replaced })),
    };
  }

  const api: Api = {
    async getAlbum(trackId) {
      const album = state.libraryAlbums?.[trackId];
      if (!album) throw new ApiError(404, 'album_not_found', 'Album unavailable');
      return album;
    },
    async previewLibraryDeletion() {
      throw new ApiError(404, 'library_delete_unavailable', 'Deletion unavailable');
    },
    async submitLibraryDeletion() {
      throw new ApiError(404, 'library_delete_unavailable', 'Deletion unavailable');
    },
    async listLibraryDeletionItems() {
      return { items: [], total: 0 };
    },
    async listDirectories(path) {
      return { path, directories: state.directories?.[path] ?? [] };
    },
    async listLibraryFiles(query, offset, limit) {
      libraryRequests.push({ jobId: null, query, offset, limit, ...(query.q === '' ? {} : { q: query.q }) });
      if (!Number.isInteger(limit) || limit < 1 || limit > 500) throw new ApiError(400, 'invalid_page_size', 'Invalid page size');
      return libraryMatches(query).slice(offset, offset + limit);
    },
    async getMissingTagCounts(query) {
      const files = libraryMatches({ ...query, missing: undefined });
      const count = (field: MissingTag) => files.filter((record) => isMissing(record, field)).length;
      return {
        max_revision: files.reduce((max, file) => Math.max(max, file.revision), 0),
        total: files.length,
        title: count('title'),
        artist: count('artist'),
        album: count('album'),
        artwork: count('artwork'),
        lyrics: count('lyrics'),
      };
    },
    async scanFile(path, signal) {
      scanned.push(path);
      const outcome = state.scans?.[path];
      if (outcome instanceof Error) throw outcome;
      if (typeof outcome === 'function') return outcome(signal);
      if (outcome !== undefined) return outcome;
      const known = inventory().find((record) => record.path === path);
      if (known === undefined) throw new ApiError(404, 'viewer_file_unavailable', 'File unavailable');
      return { change: 'unchanged', file: known };
    },
    async lookupFiles(ids) {
      lookupRequests.push([...ids]);
      const known = new Map(inventory().map((record) => [record.id, record]));
      return ids.flatMap((id) => (known.has(id) ? [known.get(id) as FileRecord] : []));
    },
    async lookupJobFiles(jobId, ids) {
      jobLookupRequests.push({ jobId, ids: [...ids] });
      getJob(jobId);
      const wanted = new Set(ids);
      return jobRows(jobId).filter((row) => row.file_id != null && wanted.has(row.file_id));
    },
    async selectLibraryFiles(query, selectedIds) {
      selectionRequests.push({ jobId: null, query, selectedIds });
      const ids = libraryMatches(query).map((record) => record.id);
      return selectedIds === undefined ? { ids, review: null } : { ids: [], review: review(ids, selectedIds) };
    },
    async listJobs({ offset, limit }) {
      const rank = (job: Job) => (isJobActive(job) ? 0 : 1);
      const ordered = [...state.jobs].sort((left, right) => rank(left) - rank(right) || right.created_at - left.created_at);
      return ordered.slice(offset, offset + limit);
    },
    async getQueue() {
      if (typeof state.queue === 'function') return state.queue(state.jobs);
      if (state.queue) return state.queue;
      return state.jobs.filter(isJobActive).sort((left, right) => left.created_at - right.created_at).map((job) => makeQueueNode(job));
    },
    async cancelQueueNode(id) {
      if (state.cancelQueuedDeletion) {
        state.cancelQueuedDeletion(id);
      } else if (Array.isArray(state.queue)) {
        state.queue = state.queue.filter((node) => node.id !== id);
      }
    },
    async getJob(id) {
      return getJob(id);
    },
    async getWorkflowSummary(id) {
      const workflow = state.workflows?.[id];
      if (workflow === undefined) throw new ApiError(404, 'job_not_found', 'Job not found');
      return structuredClone(workflow);
    },
    async getJobAttempts(id) {
      getJob(id);
      return state.attempts?.[id] ?? [];
    },
    async getCancelPreview(id, scope) {
      const job = getJob(id);
      if (!isJobActive(job)) throw new ApiError(409, 'job_already_finished', 'Job has finished');
      return { scope, step_id: id, recovery: 'resume' };
    },
    async listCleanupCandidates(id) {
      getJob(id);
      return {
        items: [], total: 0,
        summary: {
          pending: 0, needs_confirmation: 0, scan_issues: 0, bytes: 0, unknown_bytes: 0,
          found: 0, cleaned_automatically: 0, cleaned_manually: 0, invalidated: 0, failed: 0,
          freed_bytes: 0, unknown_freed_bytes: 0, automatic: null,
        },
      };
    },
    async selectCleanupCandidates(id) {
      getJob(id);
      return { ids: [] };
    },
    async listCleanupMembers() {
      throw new ApiError(404, 'cleanup_candidate_not_found', 'Candidate unavailable');
    },
    async getCleanupPreview() {
      throw new ApiError(404, 'cleanup_preview_unavailable', 'Preview unavailable');
    },
    async startCleanupOperation() {
      throw new ApiError(409, 'cleanup_selection_unavailable', 'Selection unavailable');
    },
    async listCleanupOperations(id) {
      getJob(id);
      return { items: [], total: 0 };
    },
    async listCleanupOperationItems() {
      throw new ApiError(404, 'cleanup_operation_not_found', 'Operation unavailable');
    },
    async cancelCleanupOperation() {
      throw new ApiError(404, 'cleanup_operation_not_found', 'Operation unavailable');
    },
    async getCleanupRecoverySource() {
      return { kind: 'unknown' };
    },
    async inspectCleanupOperation() {
      return [];
    },
    async reviewCleanupOperation() {
      throw new ApiError(409, 'cleanup_review_unavailable', 'Cleanup review unavailable');
    },
    async getJobStats(id) {
      const { updated, unchanged, skipped, failed, missing_tags } = getJob(id);
      const recordedResults = state.items[id]?.length;
      return {
        started_at: null,
        finished_at: null,
        queued_ms: null,
        duration_ms: null,
        average_file_ms: null,
        timed_files: 0,
        processed_files: recordedResults ?? updated + unchanged + skipped + failed,
        processed_albums: null,
        network_requests: 0,
        cache_hits: 0,
        shared_requests: 0,
        associations: 0,
        usage_complete: true,
        stats_pending: false,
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
    async cancelJob(id, request) {
      const job = getJob(id);
      if (!isJobActive(job)) throw new ApiError(409, 'job_already_finished', 'Job has finished');
      cancelled.push(id);
      const recovery = request.confirmation?.recovery ?? 'resume';
      const stopped: Job = {
        ...job, state: 'cancelled', result: null, reason: null, retry: null, wait: null,
        stages: job.stages.map((stage) => ({ ...stage, state: 'finished' })),
        recovery, can_resume: recovery !== 'unavailable',
      };
      state.jobs = state.jobs.map((candidate) => candidate.id === id ? stopped : candidate);
      return stopped;
    },
    async resumeJob(id) {
      const job = getJob(id);
      if (state.resumeFailure !== undefined) {
        const failure = state.resumeFailure;
        state.resumeFailure = undefined;
        throw failure;
      }
      if (!job.can_resume) {
        throw new ApiError(409, 'job_not_resumable', 'Job cannot be resumed');
      }
      resumed.push(id);
      const continued: Job = {
        ...job, state: 'queued', result: null, reason: null, retry: null, wait: null, stages: [],
        can_resume: false, recovery: undefined, revision: job.revision + 1,
      };
      state.jobs = state.jobs.map((candidate) => candidate.id === id ? continued : candidate);
      return continued;
    },
    async listRules() {
      return [...rules];
    },
    async getRule(id) {
      const rule = rules.find((rule) => rule.id === id);
      if (!rule) throw new ApiError(404, 'rule_not_found', 'Rule not found');
      return rule;
    },
    async getRuleReferences() {
      return [];
    },
    async createRule(body) {
      const rule = { ...body, id: crypto.randomUUID(), version: 1 };
      rules.push(rule);
      return rule;
    },
    async updateRule(id, body) {
      const index = rules.findIndex((rule) => rule.id === id && rule.version === body.version);
      if (index < 0) throw new ApiError(409, 'rule_changed', 'Rule changed');
      const rule = { ...body, id, version: body.version + 1 };
      rules[index] = rule;
      return { ...rule, affected_runs: [] };
    },
    async deleteRule(id, version) {
      const index = rules.findIndex((rule) => rule.id === id && rule.version === version);
      if (index < 0) throw new ApiError(409, 'rule_changed', 'Rule changed');
      rules.splice(index, 1);
      return { affected_runs: [] };
    },
    async createJob(body) {
      created.push(body);
      if (state.createFailure !== undefined) {
        throw state.createFailure;
      }
      const defaultDiscogs = body.kind === 'tag' && body.tagging == null && state.refinement?.catalogs?.includes('discogs');
      const tagging = normalizeTagging(body.tagging, defaultDiscogs ? ['discogs'] : []);
      const directory = body.directory ?? '';
      const preferenceDirectory = configurationDirectory(body.kind, directory, body.selection);
      const config = manualConfiguration(body, tagging);
      const job = queueJob({
        kind: body.kind,
        directory,
        tagging,
        archive_music: config.kind === 'archive_music' ? config.archive_music : null,
        duplicates: config.kind === 'find_duplicates' ? config.duplicates : null,
        cleanup_scan: config.kind === 'cleanup_scan' ? config.cleanup_scan : null,
      });
      if (body.remember_configuration && body.selection?.mode !== 'retry_items') {
        saveConfiguration(preferenceDirectory, config);
      }
      return job;
    },
    async listJobFiles(jobId, query, offset, limit) {
      itemRequests.push({
        jobId,
        query,
        offset,
        limit,
        ...(query.q === '' ? {} : { q: query.q }),
        ...(query.reason === undefined ? {} : { reason: query.reason }),
      });
      getJob(jobId);
      return jobMatches(jobId, query).slice(offset, offset + limit);
    },
    async listJobDiagnostics(jobId, query, offset, limit) {
      const job = getJob(jobId);
      const rows = jobMatches(jobId, query).slice(offset, offset + limit).map((file) => {
        const details = state.fileDetails?.[`${jobId}/${file.id}`];
        if (details instanceof Error) throw details;
        return { file, details: details ?? { file_errors: [], sources: [] } };
      });
      return { rows, snapshot: String(job.revision) };
    },
    async validateRetrySelection(jobId, ids) {
      getJob(jobId);
      return { ids: [...ids] };
    },
    async selectJobFiles(jobId, query, selectedIds) {
      selectionRequests.push({ jobId, query, selectedIds });
      const ids = selectableIds(jobMatches(jobId, query));
      return selectedIds === undefined ? { ids, review: null } : { ids: [], review: review(ids, selectedIds) };
    },
    async inspectArchive() {
      return null;
    },
    async confirmArchive() {
      throw new ApiError(409, 'archive_review_unavailable', 'Archive review unavailable');
    },
    async getJobFileDetails(jobId, rowId) {
      detailRequests.push({ jobId, rowId });
      const details = state.fileDetails?.[`${jobId}/${rowId}`];
      if (details instanceof Error) throw details;
      return details ?? { file_errors: [], sources: [] };
    },
    async getJobOutcomes(id) {
      outcomeRequests.push(id);
      const counts = new Map<JobOutcome, number>();
      for (const { result } of jobRows(id)) counts.set(result.outcome, (counts.get(result.outcome) ?? 0) + 1);
      return JOB_OUTCOMES.flatMap((outcome) => (counts.has(outcome) ? [{ outcome, count: counts.get(outcome) as number }] : []));
    },
    async getReasonCounts(id, _signal, query) {
      reasonCountRequests.push(id);
      const counts: Record<string, number> = {};
      const { kind } = getJob(id);
      for (const { result } of query ? jobMatches(id, query) : jobRows(id)) {
        const reasons = new Set(resultReasons(result));
        if (kind === 'archive_music' && result.missing.length > 0) reasons.add('missing_tags');
        for (const reason of reasons) {
          counts[reason] = (counts[reason] ?? 0) + 1;
        }
      }
      return query ? counts : { ...counts, ...state.reasonCounts?.[id] };
    },
    async listDuplicateGroups(id, query) {
      duplicateRequests.push({ jobId: id, ...query });
      const matching = (state.duplicates?.[id] ?? []).filter((group) =>
        (!query.timed_out || isUnresolvedTimeout(group)) && group.pairs.some((pair) => pairQualifies(pair, query.match_level)),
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
        } else if (failure instanceof ApiError && failure.status === 409 && failure.code === 'file_busy_timeout') {
          replaceGroup(id, groupId, { state: 'open', deletion_timed_out: true });
        }
        throw failure;
      }
      const current = (state.duplicates?.[id] ?? []).find((group) => group.id === groupId);
      state.jobs = state.jobs.map((job) =>
        job.id === id ? { ...job, unchanged: job.unchanged - body.paths.length, updated: job.updated + body.paths.length } : job,
      );
      for (const path of body.paths) removedPaths.add(path);
      state.items[id] = (state.items[id] ?? []).map((item) => {
        const result = isCompact(item) ? item : item.result;
        if (!body.paths.includes(result.path)) return item;
        const deleted = { status: 'updated' as const, reason: 'duplicate_deleted' };
        return isCompact(item) ? { ...item, ...deleted } : { ...item, result: { ...item.result, ...deleted } };
      });
      return replaceGroup(id, groupId, { state: 'resolved', deleted: [...(current?.deleted ?? []), ...body.paths] });
    },
    async keepDuplicates(id, groupId) {
      kept.push(groupId);
      return replaceGroup(id, groupId, { state: 'kept' });
    },
    async listListeners() {
      return state.listeners ?? [];
    },
    async listBatches(id, { offset, limit }) {
      return (state.batches ?? []).filter(({ job }) => job.origin?.source_id === id).slice(offset, offset + limit);
    },
    async listSources() {
      return sources.map((source) => ({ ...source, latest_runs: [] }));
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
    async updateSource(id, { config, revision }) {
      sourceRequests.push({ method: 'update', id, config });
      const current = getSource(id);
      if (current.revision !== revision) throw new ApiError(409, 'source_conflict', 'Folder changed');
      if (config.directory !== current.config.directory) {
        throw new ApiError(409, 'source_directory_locked', 'Folder cannot be changed');
      }
      const updated = { ...makeSource(config, id), revision: current.revision + 1 };
      sources = sources.map((candidate) => (candidate.id === id ? updated : candidate));
      return { ...updated, affected_runs: [] };
    },
    async deleteSource(id) {
      sourceRequests.push({ method: 'delete', id });
      getSource(id);
      sources = sources.filter((candidate) => candidate.id !== id);
      return { affected_runs: [] };
    },
    async runPlanTrigger(id, planId, triggerId, revision) {
      sourceRequests.push({ method: 'run', id, planId, triggerId });
      const source = getSource(id);
      const plan = source.config.plans?.find((item) => item.id === planId);
      const timer = plan?.triggers?.find((item) => item.id === triggerId);
      if (source.revision !== revision || !plan || !timer || [source.config, plan, timer].some((item) => item.enabled === false)) {
        throw new ApiError(409, 'source_conflict', 'Folder changed');
      }
      const task = plan.steps[0]!.task;
      const kind = task.kind === 'scan' ? 'scan' : task.kind === 'rule' ? task.task_kind : task.config.kind;
      return queueJob({ directory: source.config.directory, kind: plan.steps.length > 1 ? 'workflow' : kind });
    },
    async previewSchedule() {
      return { next_at: Date.UTC(2027, 0, 1, 3) };
    },
    async getRefinementFile(fileId) {
      return normalizeFile(editorFile(fileId));
    },
    async getViewerFile(fileId) {
      const failure = state.viewerFailures?.[fileId];
      if (failure !== undefined) throw failure;
      const files = state.viewerFiles ?? {};
      const record = recordById(fileId);
      const file = files[fileId] ?? Object.values(files).find((candidate) => candidate.file_id === fileId) ?? (record === undefined ? undefined : files[record.path]);
      if (file === undefined) throw new ApiError(404, 'viewer_file_unavailable', 'File unavailable');
      return { ...file, file_id: fileId };
    },
    viewerAudioUrl(fileId, revision) {
      return viewerUrl('audio', fileId, revision);
    },
    viewerCoverUrl(fileId, revision) {
      return viewerUrl('cover', fileId, revision);
    },
    refinementCoverUrl(fileId, revision) {
      return `http://localhost/api/refinement/cover?file_id=${encodeURIComponent(fileId)}&revision=${encodeURIComponent(revision)}`;
    },
    async getJobConfiguration(scope) {
      configurationRequests.push(structuredClone(scope));
      if (state.jobConfigurationFailure !== undefined) throw state.jobConfigurationFailure;
      const directory = configurationDirectory(scope.kind, scope.directory ?? '', scope.selection);
      const byDirectory = configurations.get(scope.kind);
      const source = byDirectory?.has(directory) ? directory : Array.from(byDirectory?.keys() ?? []).at(-1);
      return {
        config: source === undefined ? null : structuredClone(byDirectory?.get(source) ?? null),
        source_directory: source,
        selection_directory: scope.selection ? directory : undefined,
      };
    },
    async listCatalogs() {
      return (state.refinement?.catalogs ?? ['musicbrainz']) as Catalog[];
    },
    async searchReleases(query) {
      releaseSearches.push(query);
      return state.refinement?.releases?.[query.q] ?? [];
    },
    async getReleaseLyrics() { return null; },
    async searchLyrics() { return []; },
    async queueLyrics() { throw new Error('Unexpected lyrics job'); },
    async getReleaseCover() { return null; },
    async updateTagLocks({ file_id, locked_fields, revision, expected }) {
      const file = editorFile(file_id);
      const current = file.locked_fields ?? [];
      if (file.revision !== revision || current.length !== expected.length || current.some((field) => !expected.includes(field))) {
        throw new ApiError(409, 'refinement_changed', 'changed');
      }
      locks.set(file_id, locked_fields);
      return locked_fields;
    },
    async getRelease(source, id) {
      const detail = state.refinement?.details?.[`${source}:${id}`];
      if (detail === undefined) {
        throw new ApiError(404, 'release_not_found', 'missing');
      }
      return normalizeDetail(detail);
    },
    async previewRefinement(request) {
      refinementPreviews.push(request);
      return preview(request);
    },
    async confirmRefinement(confirmationId, rememberConfiguration) {
      const confirmation = confirmations.get(confirmationId);
      if (confirmation === undefined) throw new ApiError(404, 'refinement_confirmation_unavailable', 'expired');
      if (confirmation.job === null) {
        confirmation.job = queueJob({ kind: 'refine' });
        refinementJobs.push(confirmation.request);
        const { request } = confirmation;
        if (rememberConfiguration && request.kind === 'release') {
          const paths = confirmation.targets.flatMap((id) => {
            const record = recordById(id);
            return record?.availability === 'available' ? [record.path] : [];
          });
          if (paths.length) saveConfiguration(commonDirectory(paths), { kind: 'refine', prefer_cache: request.prefer_cache ?? true });
        }
      }
      return confirmation.job;
    },
  };

  return {
    api,
    configurationRequests,
    itemRequests,
    libraryRequests,
    selectionRequests,
    lookupRequests,
    jobLookupRequests,
    created,
    reasonCountRequests,
    outcomeRequests,
    detailRequests,
    sourceRequests,
    duplicateRequests,
    previews,
    deletions,
    kept,
    refinementPreviews,
    refinementJobs,
    resumed,
    scanned,
    cancelled,
    releaseSearches,
  };
}

function comparePaths(left: string, right: string): number {
  const a = left.split('/');
  const b = right.split('/');
  for (let index = 0; index < Math.min(a.length, b.length); index += 1) {
    if (a[index] !== b[index]) return Buffer.compare(Buffer.from(a[index]!), Buffer.from(b[index]!));
  }
  return a.length - b.length;
}

function viewerUrl(kind: 'audio' | 'cover', fileId: string, revision: string): string {
  const query = new URLSearchParams({ file_id: fileId, revision });
  return `http://localhost/api/viewer/${kind}?${query}`;
}
