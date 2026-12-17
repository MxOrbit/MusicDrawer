import { afterEach, describe, expect, it, vi } from 'vitest';
import { makeFile, makeJob, makeJobFile, makeQueueNode, makeSource } from '../test/fakeApi';
import { createApi, MAX_PAGE } from './client';
import type { JobPreferenceScope } from './types';

function stubFetch(response: Response) {
  const fetchStub = vi.fn<(request: Request) => Promise<Response>>().mockImplementation(async () => response.clone());
  vi.stubGlobal('fetch', fetchStub);
  return fetchStub;
}

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
}

describe('job control endpoints', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('posts the opening scope with the complete selection and reads the saved configuration', async () => {
    const api = createApi('http://localhost');
    const config = { kind: 'refine', prefer_cache: false };
    const fetchStub = stubFetch(jsonResponse({ config }));
    const scope: JobPreferenceScope = { kind: 'refine', selection: { mode: 'files', ids: ['file-1', 'off-page-file'] } };
    const controller = new AbortController();

    await expect(api.getJobConfiguration(scope, controller.signal)).resolves.toEqual({ config });
    const request = fetchStub.mock.calls[0]?.[0];
    expect(request).toMatchObject({ method: 'POST', url: 'http://localhost/api/jobs/preferences', cache: 'no-store' });
    await expect(request?.json()).resolves.toEqual(scope);
    controller.abort();
    expect(request?.signal.aborted).toBe(true);

    fetchStub.mockResolvedValueOnce(jsonResponse({ config: null }));
    await expect(api.getJobConfiguration({ kind: 'scan', directory: 'Inbox/2026' })).resolves.toEqual({ config: null });
    await expect(fetchStub.mock.calls[1]?.[0].json()).resolves.toEqual({ kind: 'scan', directory: 'Inbox/2026' });

    fetchStub.mockResolvedValueOnce(jsonResponse({ code: 'selection_changed' }, 409));
    await expect(api.getJobConfiguration(scope)).rejects.toMatchObject({ status: 409, code: 'selection_changed' });
  });

  it.each([true, false])('passes the manual configuration write intent (%s)', async (remember) => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse(makeJob(), 202));
    const body = { kind: 'scan', directory: 'Inbox', remember_configuration: remember } as const;
    await api.createJob(body);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'POST', url: 'http://localhost/api/jobs' });
    await expect(fetchStub.mock.calls[0]?.[0].json()).resolves.toEqual(body);
  });

  it('reads the ordered queue and cancels a deletion without asking for a response body', async () => {
    const api = createApi('http://localhost');
    const job = makeJob({ kind: 'find_duplicates' });
    const queue = [makeQueueNode(job, { id: 'delete-1', deletion: true, state: 'queued' })];
    const fetchStub = stubFetch(jsonResponse(queue));
    expect(await api.getQueue()).toEqual(queue);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'GET', url: 'http://localhost/api/queue' });

    fetchStub.mockResolvedValueOnce(new Response(null, { status: 204 }));
    await expect(api.cancelQueueNode('delete-1')).resolves.toBeUndefined();
    expect(fetchStub.mock.calls[1]?.[0]).toMatchObject({ method: 'POST', url: 'http://localhost/api/queue/delete-1/cancel' });

    fetchStub.mockResolvedValueOnce(jsonResponse({ code: 'job_already_finished' }, 409));
    await expect(api.cancelQueueNode('delete-1')).rejects.toMatchObject({ status: 409, code: 'job_already_finished' });
  });

  it('fetches stats and returns the cancellation snapshot from a 202 response', async () => {
    const api = createApi('http://localhost');
    const stats = { file_waiting: { count: 0, paths: [] } };
    const fetchStub = stubFetch(jsonResponse(stats));
    expect(await api.getJobStats('job-1')).toEqual(stats);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'GET', url: 'http://localhost/api/jobs/job-1/stats' });

    const snapshot = makeJob({ state: 'running', updated: 2 });
    fetchStub.mockResolvedValue(jsonResponse(snapshot, 202));
    const confirmation = { scope: 'step', step_id: 'scan-step', recovery: 'restart' } as const;
    expect(await api.cancelJob('job-1', { scope: 'step', confirmation })).toEqual(snapshot);
    const request = fetchStub.mock.calls[1]?.[0];
    expect(request).toMatchObject({ method: 'POST', url: 'http://localhost/api/jobs/job-1/cancel' });
    await expect(request?.json()).resolves.toEqual({ scope: 'step', confirmation });

    fetchStub.mockResolvedValue(jsonResponse({ code: 'cancel_preview_changed' }, 409));
    await expect(api.cancelJob('job-1', { scope: 'step', confirmation })).rejects.toMatchObject({ status: 409, code: 'cancel_preview_changed' });
  });

  it('loads the workflow, attempts of a child and a fresh scoped preview', async () => {
    const api = createApi('http://localhost');
    const child = makeJob({ id: 'scan-step' });
    const attempts = [{ number: 2, reason: 'user_continued', started_at: null }];
    const summary = { steps: [{ ordinal: 1, key: 'scan', job: child, attempts, cancelled_with_run: false }], involved_files: 1 };
    const fetchStub = stubFetch(jsonResponse(summary));
    await expect(api.getWorkflowSummary('workflow/1')).resolves.toEqual(summary);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ url: 'http://localhost/api/jobs/workflow%2F1/workflow' });

    fetchStub.mockResolvedValue(jsonResponse(attempts));
    await expect(api.getJobAttempts(child.id)).resolves.toEqual(attempts);
    expect(fetchStub.mock.calls[1]?.[0]).toMatchObject({ url: 'http://localhost/api/jobs/scan-step/attempts' });

    const preview = { scope: 'run', step_id: child.id, recovery: 'unavailable' };
    fetchStub.mockResolvedValue(jsonResponse(preview));
    await expect(api.getCancelPreview('workflow/1', 'run')).resolves.toEqual(preview);
    expect(fetchStub.mock.calls[2]?.[0]).toMatchObject({ url: 'http://localhost/api/jobs/workflow%2F1/cancel-preview?scope=run', cache: 'no-store' });
  });
});

describe('file listing and selection', () => {
  afterEach(() => vi.unstubAllGlobals());

  const params = (request: Request) => Object.fromEntries(new URL(request.url).searchParams);

  it('sends the literal search text, tag conditions and outcome filter to a job list', async () => {
    const api = createApi('http://localhost');
    const rows = [makeJobFile(1)];
    const fetchStub = stubFetch(jsonResponse(rows));
    const q = '現場 & 50%_!';
    const query = { q: `  ${q} `, conditions: [{ field: 'album', value: 'Blue Train' }, { field: 'track', value: '3' }] as const, reason: 'missing_tags', outcomes: ['failed', 'no_data'] as const };

    expect(await api.listJobFiles('job-1', query, 100, 100)).toEqual(rows);
    const request = fetchStub.mock.calls[0]?.[0] as Request;
    expect([request.method, new URL(request.url).pathname]).toEqual(['GET', '/api/jobs/job-1/items']);
    expect(params(request)).toEqual({ q, album: 'Blue Train', track: '3', reason: 'missing_tags', outcomes: 'failed,no_data', offset: '100', limit: '100' });
  });

  it('sends an empty outcome choice as an empty value and counts a job by outcome', async () => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse([]));
    await api.listJobFiles('job-1', { q: '', conditions: [], outcomes: [] }, 0, 100);
    expect(params(fetchStub.mock.calls[0]?.[0] as Request)).toEqual({ outcomes: '', offset: '0', limit: '100' });
    fetchStub.mockResolvedValue(jsonResponse([{ outcome: 'failed', count: 2 }]));
    expect(await api.getJobOutcomes('job-1')).toEqual([{ outcome: 'failed', count: 2 }]);
    expect(new URL((fetchStub.mock.calls[1]?.[0] as Request).url).pathname).toBe('/api/jobs/job-1/outcomes');
  });

  it('lists the files of a folder and leaves the folder out for a job list', async () => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse([makeFile(1)]));
    await api.listLibraryFiles({ directory: 'Jazz/Coltrane', q: '', conditions: [] }, 0, 100);
    expect(params(fetchStub.mock.calls[0]?.[0] as Request)).toEqual({ directory: 'Jazz/Coltrane', offset: '0', limit: '100' });
    await api.listLibraryFiles({ directory: '', q: '', conditions: [] }, 0, 100);
    expect(params(fetchStub.mock.calls[1]?.[0] as Request)).toEqual({ directory: '', offset: '0', limit: '100' });
    await api.listJobFiles('job-1', { q: '', conditions: [] }, 0, 100);
    expect(params(fetchStub.mock.calls[2]?.[0] as Request)).toEqual({ offset: '0', limit: '100' });
  });

  it('selects every matching file in one request and reviews a selection without asking for IDs', async () => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse({ ids: ['file-1', 'file-2'] }));
    const query = { directory: 'Inbox', q: 'live', conditions: [{ field: 'artist', value: 'Band' }] as const };

    expect(await api.selectLibraryFiles(query)).toEqual({ ids: ['file-1', 'file-2'], review: null });
    const all = fetchStub.mock.calls[0]?.[0] as Request;
    expect([all.method, new URL(all.url).pathname]).toEqual(['POST', '/api/library/selection']);
    expect(await all.json()).toEqual({ directory: 'Inbox', q: 'live', artist: 'Band' });

    const review = { total: 2, hidden: 1, unavailable: 1, unavailable_ids: ['file-9'], matching: 2 };
    fetchStub.mockResolvedValue(jsonResponse({ ids: [], review }));
    expect(await api.selectJobFiles('job-1', { q: '', conditions: [], reason: 'missing_tags', outcomes: ['no_data'] }, ['file-1', 'file-9'])).toEqual({ ids: [], review });
    const reviewed = fetchStub.mock.calls[1]?.[0] as Request;
    expect(new URL(reviewed.url).pathname).toBe('/api/jobs/job-1/selection');
    expect(await reviewed.json()).toEqual({ reason: 'missing_tags', outcomes: 'no_data', selected_ids: ['file-1', 'file-9'] });
  });

  it('sends the duplicate timeout filter before paging and omits it for the ordinary list', async () => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse([]));
    const query = { match_level: 'strict', offset: 20, limit: 20 } as const;
    await api.listDuplicateGroups('job-1', { ...query, timed_out: true });
    expect(params(fetchStub.mock.calls[0]?.[0] as Request)).toEqual({
      match_level: 'strict', timed_out: 'true', offset: '20', limit: '20',
    });

    await api.listDuplicateGroups('job-1', query);
    expect(params(fetchStub.mock.calls[1]?.[0] as Request)).not.toHaveProperty('timed_out');
  });

  it('looks files up by ID in pages of at most 500 and keeps the answers in order', async () => {
    const api = createApi('http://localhost');
    const ids = Array.from({ length: MAX_PAGE + 1 }, (_, index) => `file-${index}`);
    const fetchStub = vi.fn<(request: Request) => Promise<Response>>(async (request) => {
      const { ids: asked } = (await request.json()) as { ids: string[] };
      return jsonResponse(asked.map((id) => makeFile(Number(id.slice(5)))));
    });
    vi.stubGlobal('fetch', fetchStub);

    const records = await api.lookupFiles(ids);
    expect(records.map((record) => record.id)).toEqual(ids);
    expect(fetchStub).toHaveBeenCalledTimes(2);
    expect(new URL(fetchStub.mock.calls[0]![0].url).pathname).toBe('/api/library/records');
  });

  it('looks job rows up by ID in one request, however many IDs there are', async () => {
    const api = createApi('http://localhost');
    const controller = new AbortController();
    const fetchStub = vi.fn<(request: Request) => Promise<Response>>(async () => jsonResponse([]));
    vi.stubGlobal('fetch', fetchStub);

    const ids = Array.from({ length: MAX_PAGE * 3 }, (_, index) => `file-${index}`);
    await api.lookupJobFiles('job-1', ids, controller.signal);

    expect(fetchStub).toHaveBeenCalledTimes(1);
    const request = fetchStub.mock.calls[0]![0];
    expect(new URL(request.url).pathname).toBe('/api/jobs/job-1/records');
    expect(((await request.json()) as { ids: string[] }).ids).toEqual(ids);
  });

  it('stops a long lookup when it is aborted', async () => {
    const api = createApi('http://localhost');
    const controller = new AbortController();
    const fetchStub = vi.fn<(request: Request) => Promise<Response>>(async () => {
      controller.abort();
      return jsonResponse([]);
    });
    vi.stubGlobal('fetch', fetchStub);
    await expect(api.lookupFiles(Array.from({ length: MAX_PAGE * 3 }, (_, index) => `f${index}`), controller.signal)).rejects.toBeDefined();
    expect(fetchStub).toHaveBeenCalledTimes(1);
  });

  it('pages the job list and addresses viewer and cover files by ID', async () => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse([makeJob()]));
    await api.listJobs({ offset: 50, limit: 50 });
    expect(params(fetchStub.mock.calls[0]?.[0] as Request)).toEqual({ offset: '50', limit: '50' });

    expect(api.viewerAudioUrl('file-1', 'rev 1')).toBe('http://localhost/api/viewer/audio?file_id=file-1&revision=rev+1');
    expect(api.viewerCoverUrl('file-1', 'rev-1')).toBe('http://localhost/api/viewer/cover?file_id=file-1&revision=rev-1');
    expect(api.refinementCoverUrl('file-1', 'rev-1')).toBe('http://localhost/api/refinement/cover?file_id=file-1&revision=rev-1');
  });
});

describe('manual edit and resume endpoints', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('asks the server for searches and release details without using the browser HTTP cache', async () => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse([]));
    await api.searchReleases({ source: 'musicbrainz', kind: 'album', q: 'Example Album' });
    const search = fetchStub.mock.calls[0]![0];
    expect(search.cache).toBe('no-store');
    expect(Object.fromEntries(new URL(search.url).searchParams)).toEqual({ source: 'musicbrainz', kind: 'album', q: 'Example Album' });

    fetchStub.mockImplementation(async () => jsonResponse({ release: { source: 'musicbrainz', id: 'edition', title: 'Example Album' }, tracks: [], revision: 'current' }));
    await expect(api.getRelease('musicbrainz', 'edition', false)).resolves.toMatchObject({ revision: 'current' });
    const detail = fetchStub.mock.calls[1]![0];
    expect(detail.cache).toBe('no-store');
    expect(new URL(detail.url).searchParams.get('prefer_cache')).toBe('false');
  });

  it('previews a bulk edit and confirms it with the confirmation ID only', async () => {
    const api = createApi('http://localhost');
    const preview = { confirmation_id: 'c-1', selected_count: 2, target_count: 2, matched_count: 0, unavailable_file_ids: [], field_counts: [{ field: 'album', count: 2, replaced_count: 1 }] };
    const fetchStub = stubFetch(jsonResponse(preview));
    const body = { kind: 'bulk_patch' as const, file_ids: ['file-1', 'file-2'], patch: { set: { album: 'Blue Train' }, clear: ['date' as const] } };

    expect(await api.previewRefinement(body)).toEqual(preview);
    const previewRequest = fetchStub.mock.calls[0]?.[0] as Request;
    expect([previewRequest.method, new URL(previewRequest.url).pathname]).toEqual(['POST', '/api/refinement/preview']);
    expect(await previewRequest.json()).toEqual(body);

    const job = makeJob({ kind: 'refine', state: 'queued' });
    fetchStub.mockResolvedValue(jsonResponse(job, 202));
    expect(await api.confirmRefinement('c-1')).toEqual(job);
    const confirmRequest = fetchStub.mock.calls[1]?.[0] as Request;
    expect(new URL(confirmRequest.url).pathname).toBe('/api/refinement/jobs');
    expect(await confirmRequest.json()).toEqual({ confirmation_id: 'c-1' });

    fetchStub.mockResolvedValue(jsonResponse({ code: 'refinement_release_changed' }, 409));
    await expect(api.previewRefinement(body)).rejects.toMatchObject({ status: 409, code: 'refinement_release_changed' });
  });

  it('reads one file for the editor by its ID', async () => {
    const api = createApi('http://localhost');
    const fetchStub = stubFetch(jsonResponse({ file_id: 'file-1', path: 'Inbox/a.flac', revision: 'rev-1', tags: { title: 'Intro' }, has_cover: false }));
    const file = await api.getRefinementFile('file-1');
    expect(new URL((fetchStub.mock.calls[0]?.[0] as Request).url).searchParams.get('file_id')).toBe('file-1');
    expect(file).toMatchObject({ file_id: 'file-1', tags: { title: 'Intro', artist: '', track: null } });
  });

  it('resumes a job and reports why it could not', async () => {
    const api = createApi('http://localhost');
    const job = makeJob({ state: 'queued', can_resume: false });
    const fetchStub = stubFetch(jsonResponse(job, 202));
    expect(await api.resumeJob('job-1')).toEqual(job);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'POST', url: 'http://localhost/api/jobs/job-1/resume' });

    fetchStub.mockResolvedValue(jsonResponse({ code: 'job_not_resumable' }, 409));
    await expect(api.resumeJob('job-1')).rejects.toMatchObject({ status: 409, code: 'job_not_resumable' });
  });
});

describe('source endpoints', () => {
  const api = createApi('http://localhost');

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('lists sources with recent runs and sends the expected revision for updates', async () => {
    const source = makeSource({ plans: [{ id: 'nightly', name: 'Nightly', steps: [{ id: 'scan', task: { kind: 'scan' }, mode: 'whole_directory' }] }] });
    const view = { ...source, latest_runs: [{
      plan_id: 'nightly', job_id: 'run-1', state: 'finished', result: 'succeeded',
      reminders: { needs_review: 0, related_incomplete: 0 }, retry: null, wait: null, stages: [],
    }] };
    const fetchStub = stubFetch(jsonResponse([view]));
    expect(await api.listSources()).toEqual([view]);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'GET', url: 'http://localhost/api/sources' });

    fetchStub.mockResolvedValue(jsonResponse(source, 201));
    expect(await api.createSource(source.config)).toEqual(source);
    const create = fetchStub.mock.calls[1]?.[0] as Request;
    expect([create.method, create.url]).toEqual(['POST', 'http://localhost/api/sources']);
    expect(await create.json()).toEqual(source.config);

    const saved = { ...source, revision: 2, affected_runs: ['run-1'] };
    fetchStub.mockResolvedValue(jsonResponse(saved));
    const body = { revision: source.revision, config: source.config };
    expect(await api.updateSource(source.id, body)).toEqual(saved);
    const update = fetchStub.mock.calls[2]?.[0] as Request;
    expect([update.method, update.url]).toEqual(['PUT', 'http://localhost/api/sources/source-1']);
    expect(await update.json()).toEqual(body);
  });

  it('deletes a source by revision and returns the affected runs', async () => {
    const affected = { affected_runs: ['run-2'] };
    const fetchStub = stubFetch(jsonResponse(affected));
    await expect(api.deleteSource('source-1', 7)).resolves.toEqual(affected);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'DELETE', url: 'http://localhost/api/sources/source-1?revision=7' });

    fetchStub.mockResolvedValue(jsonResponse({ code: 'source_not_found' }, 404));
    await expect(api.deleteSource('source-1', 7)).rejects.toMatchObject({ status: 404, code: 'source_not_found' });
  });

  it.each(['scan', 'workflow'] as const)('runs a saved timer at the configured API origin and returns its %s job', async (kind) => {
    const client = createApi('http://localhost:3014');
    const job = makeJob({ kind, state: 'queued' });
    const fetchStub = stubFetch(jsonResponse(job, 202));
    expect(await client.runPlanTrigger('source-1', 'nightly', 'daily', 1)).toEqual(job);
    const url = 'http://localhost:3014/api/sources/source-1/plans/nightly/triggers/daily/run?revision=1';
    expect(fetchStub).toHaveBeenCalledTimes(1);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'POST', url, body: null });

    fetchStub.mockResolvedValueOnce(jsonResponse({ code: 'source_conflict' }, 409));
    await expect(client.runPlanTrigger('source-1', 'nightly', 'daily', 1)).rejects.toMatchObject({
      status: 409, code: 'source_conflict',
    });
  });

  it('posts the schedule itself for the next time in epoch milliseconds', async () => {
    const schedule = { kind: 'weekly', time: '02:00', timezone: 'Europe/Berlin', weekdays: [1, 3, 5] } as const;
    const next = { next_at: Date.UTC(2027, 0, 1, 1) };
    const fetchStub = stubFetch(jsonResponse(next));

    await expect(api.previewSchedule({ ...schedule, weekdays: [...schedule.weekdays] })).resolves.toEqual(next);
    const request = fetchStub.mock.calls[0]?.[0] as Request;
    expect([request.method, request.url]).toEqual(['POST', 'http://localhost/api/sources/preview']);
    expect(await request.json()).toEqual(schedule);
  });

  it('receives rule update and delete impacts and maps an empty 204 to no affected runs', async () => {
    const rule = { id: 'maintenance', name: 'Maintenance', version: 2, config: { kind: 'cleanup_scan', cleanup_scan: {} } } as const;
    const affected = { affected_runs: ['run-4'] };
    const fetchStub = stubFetch(jsonResponse({ ...rule, ...affected }));
    const body = { version: 1, name: rule.name, config: rule.config };
    expect(await api.updateRule(rule.id, body)).toEqual({ ...rule, ...affected });

    fetchStub.mockResolvedValueOnce(jsonResponse(affected)).mockResolvedValueOnce(new Response(null, { status: 204 }));
    await expect(api.deleteRule(rule.id, rule.version)).resolves.toEqual(affected);
    await expect(api.deleteRule(rule.id, rule.version)).resolves.toEqual({ affected_runs: [] });
  });
});

describe('single-file scan', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('posts the root-relative path and returns the change with the current record', async () => {
    const api = createApi('http://localhost');
    const answer = { change: 'replaced', file: makeFile(2), replaced_file_id: 'file-1' };
    const fetchStub = stubFetch(jsonResponse(answer));

    expect(await api.scanFile('Inbox/track-0002.flac')).toEqual(answer);
    const request = fetchStub.mock.calls[0]?.[0] as Request;
    expect([request.method, request.url]).toEqual(['POST', 'http://localhost/api/library/scan-file']);
    expect(await request.clone().json()).toEqual({ path: 'Inbox/track-0002.flac' });
  });

  it.each([
    [400, 'invalid_query'],
    [404, 'viewer_file_unavailable'],
    [409, 'source_file_changed'],
    [409, 'file_busy'],
  ])('throws the %i answer %s with its code', async (status, code) => {
    const api = createApi('http://localhost');
    stubFetch(jsonResponse({ code }, status));
    await expect(api.scanFile('a.flac')).rejects.toMatchObject({ status, code });
  });

  it('stops when the caller aborts', async () => {
    const api = createApi('http://localhost');
    vi.stubGlobal('fetch', vi.fn((request: Request) => new Promise((_resolve, reject) => {
      request.signal.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
    })));
    const controller = new AbortController();
    const pending = api.scanFile('a.flac', controller.signal);
    controller.abort();
    await expect(pending).rejects.toMatchObject({ name: 'AbortError' });
  });
});
