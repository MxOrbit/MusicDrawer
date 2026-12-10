import { afterEach, describe, expect, it, vi } from 'vitest';
import { makeItem, makeJob, makeSource } from '../test/fakeApi';
import { createApi, MAX_ITEMS_PER_REQUEST } from './client';
import { ApiError } from './errors';

function stubFetch(response: Response) {
  const fetchStub = vi.fn<(request: Request) => Promise<Response>>().mockResolvedValue(response);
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

  it('fetches stats and returns the cancellation snapshot from a 202 response', async () => {
    const api = createApi('http://localhost');
    const stats = { file_waiting: { count: 0, paths: [] } };
    const fetchStub = stubFetch(jsonResponse(stats));
    expect(await api.getJobStats('job-1')).toEqual(stats);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'GET', url: 'http://localhost/api/jobs/job-1/stats' });

    const snapshot = makeJob({ status: 'running', updated: 2 });
    fetchStub.mockResolvedValue(jsonResponse(snapshot, 202));
    expect(await api.cancelJob('job-1')).toEqual(snapshot);
    expect(fetchStub.mock.calls[1]?.[0]).toMatchObject({ method: 'POST', url: 'http://localhost/api/jobs/job-1/cancel' });

    fetchStub.mockResolvedValue(jsonResponse({ code: 'job_already_finished' }, 409));
    await expect(api.cancelJob('job-1')).rejects.toMatchObject({ status: 409, code: 'job_already_finished' });
  });
});

describe('job item search', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('sends the same literal query and outcome on every bulk page', async () => {
    const api = createApi('http://localhost');
    const first = Array.from({ length: MAX_ITEMS_PER_REQUEST }, (_, index) => makeItem(index));
    const last = makeItem(first.length);
    const fetchStub = stubFetch(jsonResponse([]));
    fetchStub.mockResolvedValueOnce(jsonResponse(first)).mockResolvedValueOnce(jsonResponse([last]));

    const q = '現場 & 50%_!';
    expect(await api.fetchAllJobItems('job-1', 'missing_tags', { q })).toEqual([...first, last]);
    expect(fetchStub.mock.calls.map(([request]) => Object.fromEntries(new URL(request.url).searchParams))).toEqual([
      { offset: '0', limit: String(MAX_ITEMS_PER_REQUEST), reason: 'missing_tags', q },
      { offset: String(MAX_ITEMS_PER_REQUEST), limit: String(MAX_ITEMS_PER_REQUEST), reason: 'missing_tags', q },
    ]);
  });
});

describe('source endpoints', () => {
  const api = createApi('http://localhost');

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('lists, creates and updates sources with the config as the JSON body', async () => {
    const source = makeSource();
    const fetchStub = stubFetch(jsonResponse([source]));
    expect(await api.listSources()).toEqual([source]);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'GET', url: 'http://localhost/api/sources' });

    fetchStub.mockResolvedValue(jsonResponse(source, 201));
    expect(await api.createSource(source.config)).toEqual(source);
    const create = fetchStub.mock.calls[1]?.[0] as Request;
    expect([create.method, create.url]).toEqual(['POST', 'http://localhost/api/sources']);
    expect(await create.json()).toEqual(source.config);

    fetchStub.mockResolvedValue(jsonResponse(source));
    await api.updateSource('source-1', source.config);
    const update = fetchStub.mock.calls[2]?.[0] as Request;
    expect([update.method, update.url]).toEqual(['PUT', 'http://localhost/api/sources/source-1']);
    expect(await update.json()).toEqual(source.config);
  });

  it('treats an empty 204 response as a successful delete and reports a failed one', async () => {
    const fetchStub = stubFetch(new Response(null, { status: 204 }));
    await expect(api.deleteSource('source-1')).resolves.toBeUndefined();
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'DELETE', url: 'http://localhost/api/sources/source-1' });

    fetchStub.mockResolvedValue(jsonResponse({ code: 'source_not_found' }, 404));
    await expect(api.deleteSource('source-1')).rejects.toMatchObject({ status: 404, code: 'source_not_found' });
  });

  it('returns the job that a scan started and surfaces the error code of a rejected one', async () => {
    const job = makeJob({ status: 'queued', origin: { source_id: 'source-1', trigger: 'manual' } });
    const fetchStub = stubFetch(jsonResponse(job, 202));
    expect(await api.scanSource('source-1')).toEqual(job);
    expect(fetchStub.mock.calls[0]?.[0]).toMatchObject({ method: 'POST', url: 'http://localhost/api/sources/source-1/scan' });

    fetchStub.mockResolvedValue(jsonResponse({ code: 'source_directory_locked' }, 409));
    await expect(api.scanSource('source-1')).rejects.toBeInstanceOf(ApiError);
  });
});
