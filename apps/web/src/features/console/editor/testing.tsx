import { render } from '@testing-library/react';
import type { Api } from '../../../api/client';
import { ApiError } from '../../../api/errors';
import { Providers } from '../../../app/Providers';
import { appI18n } from '../../../i18n';
import { editorMessages } from './messages';
import type { Catalog, EditorApi, EditorFile, EditorRelease, FileRecord, Job, RefinementPreview, RefinementRequest } from './types';
import type { ReactElement } from 'react';

type TestEditorApi = EditorApi & Pick<Api, 'getJobConfiguration' | 'getReleaseLyrics' | 'searchLyrics' | 'queueLyrics' | 'lookupJobFiles'>;

/** Makes the editor's own English messages available to tests before the shell merges them. */
export function loadEditorMessages(): void {
  appI18n.addResourceBundle('en', 'translation', editorMessages.en, true, true);
}

export const RELEASE_ID = '3b8a4c1e-9f0d-4e2a-8b6c-1d2e3f4a5b6c';

export function makeJob(overrides: Partial<Job> = {}): Job {
  const state = overrides.state ?? 'queued';
  return {
    id: 'job-1',
    kind: 'refine',
    directory: '',
    state,
    result: state === 'finished' ? 'succeeded' : null,
    stages: [],
    reminders: { needs_review: 0, related_incomplete: 0 },
    retry: null,
    wait: null,
    reason: null,
    created_at: 0,
    updated: 0,
    unchanged: 0,
    skipped: 0,
    failed: 0,
    missing_tags: 0,
    ...overrides,
  } as Job;
}

export function makeRecord(id: string, media: Partial<NonNullable<FileRecord['media']>> = {}, availability: FileRecord['availability'] = 'available'): FileRecord {
  return { id, path: `Inbox/${id}.flac`, revision: 1, availability, media: { has_cover: false, ...media } };
}

export interface FakeEditor {
  api: TestEditorApi;
  previews: RefinementRequest[];
  confirmations: string[];
}

export interface FakeEditorState {
  files?: Record<string, EditorFile>;
  records?: FileRecord[];
  catalogs?: Catalog[];
  releases?: Record<string, EditorRelease>;
  /** Replaces the preview the server answers. */
  preview?: (request: RefinementRequest) => RefinementPreview;
  previewError?: Error;
  confirmError?: Error;
  getJobConfiguration?: TestEditorApi['getJobConfiguration'];
  jobs?: Job[];
}

export function createFakeEditor(state: FakeEditorState = {}): FakeEditor {
  const previews: RefinementRequest[] = [];
  const confirmations: string[] = [];
  const jobs = [...(state.jobs ?? [makeJob()])];
  const api: TestEditorApi = {
    async getRefinementFile(fileId) {
      const file = state.files?.[fileId];
      if (file === undefined) throw new ApiError(404, 'refinement_file_unavailable', 'missing');
      return file;
    },
    refinementCoverUrl: (fileId, revision) => `/api/refinement/cover?file_id=${fileId}&revision=${revision}`,
    async getReleaseLyrics() { return null; },
    async searchLyrics() { return []; },
    async lookupJobFiles() { return []; },
    async queueLyrics() { throw new Error('Unexpected lyrics job'); },
    async getReleaseCover() { return null; },
    async updateTagLocks({ file_id, locked_fields }) {
      const file = state.files?.[file_id];
      if (file && state.files) state.files[file_id] = { ...file, locked_fields };
      return locked_fields;
    },
    async lookupFiles(ids) {
      return (state.records ?? []).filter((record) => ids.includes(record.id));
    },
    async previewRefinement(request) {
      previews.push(request);
      if (state.previewError !== undefined) throw state.previewError;
      if (state.preview !== undefined) return state.preview(request);
      return { confirmation_id: '11111111-1111-4111-8111-111111111111', selected_count: 1, target_count: 1, matched_count: 0, unavailable_file_ids: [], field_counts: [] };
    },
    async confirmRefinement(confirmationId) {
      confirmations.push(confirmationId);
      if (state.confirmError !== undefined) throw state.confirmError;
      return jobs[0]!;
    },
    getJobConfiguration: state.getJobConfiguration ?? (async () => ({ config: null })),
    async getJob() {
      return jobs.length > 1 ? (jobs.shift() as Job) : jobs[0]!;
    },
    async listCatalogs() {
      return state.catalogs ?? ['musicbrainz'];
    },
    async searchReleases() {
      return Object.values(state.releases ?? {}).map((entry) => entry.release);
    },
    async getRelease(source, id) {
      const release = state.releases?.[`${source}:${id}`];
      if (release === undefined) throw new ApiError(404, 'release_not_found', 'missing');
      return release;
    },
  };
  return { api, previews, confirmations };
}

export function renderEditor(ui: ReactElement, fake: FakeEditor) {
  return render(<Providers api={fake.api as unknown as Api}>{ui}</Providers>);
}
