import { afterEach, describe, expect, it, vi } from 'vitest';
import { makeJob, makeSource } from '../test/fakeApi';
import { createApi } from './client';
import { ApiError } from './errors';

function stubFetch(response: Response) {
  const fetchStub = vi.fn<(request: Request) => Promise<Response>>().mockResolvedValue(response);
  vi.stubGlobal('fetch', fetchStub);
  return fetchStub;
}

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
}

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
