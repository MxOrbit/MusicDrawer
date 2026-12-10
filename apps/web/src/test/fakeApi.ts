import { MAX_ITEMS_PER_REQUEST, type Api } from '../api/client';
import type { Job, JobItem, Source, SourceConfig } from '../api/types';
import { resolveSourceConfig } from '../features/sources/form';

export function makeJob(overrides: Partial<Job> = {}): Job {
  return {
    id: 'job-1',
    kind: 'scan',
    directory: '',
    tagging: { match_mode: 'strict', overwrite: false },
    archive: null,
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

export interface FakeApiState {
  jobs: Job[];
  items: Record<string, JobItem[]>;
  directories?: Record<string, string[]>;
  createFailure?: Error;
  sources?: Source[];
  sourceSaveFailure?: Error;
  scanFailure?: Error;
}

export function createFakeApi(state: FakeApiState) {
  const itemRequests: { offset: number; limit: number; reason?: string }[] = [];
  const created: unknown[] = [];
  const reasonCountRequests: string[] = [];
  const sourceRequests: { method: 'create' | 'update' | 'delete' | 'scan'; id?: string; config?: SourceConfig }[] = [];
  let sources = state.sources ?? [];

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

  return { api, itemRequests, created, reasonCountRequests, sourceRequests };
}
