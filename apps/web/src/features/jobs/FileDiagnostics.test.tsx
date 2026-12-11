import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { ApiError } from '../../api/errors';
import type { FileResult, JobFileDetails } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeFile, makeJob, makeJobFile, type FakeApiState } from '../../test/fakeApi';
import { ViewStore, ViewStoreContext } from '../console/viewStore';

function renderApp(path: string, state: Partial<FakeApiState> = {}) {
  window.history.replaceState(null, '', path);
  const fake = createFakeApi({ jobs: [], items: {}, ...state });
  render(
    <ViewStoreContext.Provider value={new ViewStore(null)}>
      <Providers api={fake.api}>
        <App />
      </Providers>
    </ViewStoreContext.Provider>,
  );
  return fake;
}

const file = makeFile(1, { path: 'Inbox/a.flac', media: { title: 'Intro', artist: 'Band', has_cover: false } });
const viewer = { file_id: file.id, path: file.path, revision: 'view-1', format: 'FLAC', size: 180_000, media: { title: 'Intro', has_cover: false } };
const failedRead: Partial<FileResult> = { status: 'failed', reason: 'read_failed', missing: [], path: file.path, actual_path: file.path };

const details: JobFileDetails = {
  file_errors: [{ stage: 'read', message: 'lofty: unexpected end of stream at byte 4096' }],
  sources: [
    { catalog: 'musicbrainz', outcome: 'failed', fields: [], reason: 'catalog_rate_limited', errors: [{ field: null, message: 'HTTP 503 from musicbrainz.org' }] },
    { catalog: 'discogs', outcome: 'no_match', fields: [], reason: 'no_match', errors: [] },
    { catalog: 'qqmusic', outcome: 'found', fields: ['title', 'artwork'], reason: null, errors: [{ field: 'artwork', message: 'cover answered 404' }] },
    { catalog: 'kugou', outcome: 'not_queried', fields: [], reason: null, errors: [] },
  ],
};

async function openRow(user: ReturnType<typeof userEvent.setup>, name: string) {
  await user.click(await screen.findByRole('button', { name }));
  return within(await screen.findByRole('complementary', { name: 'Inspector' }));
}

afterEach(async () => {
  await appI18n.changeLanguage('en');
});

describe('why a job result came out as it did', () => {
  beforeEach(() => window.localStorage.clear());

  it('asks for the details only when the file panel opens and shows the file error and every source', async () => {
    const user = userEvent.setup();
    const { detailRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
      fileDetails: { 'job-1/row-1': details },
    });

    await screen.findByRole('button', { name: 'View a.flac' });
    expect(detailRequests).toEqual([]);

    const panel = await openRow(user, 'View a.flac');
    const section = await panel.findByRole('region', { name: 'Why this result' });
    expect(detailRequests).toEqual([{ jobId: 'job-1', rowId: 'row-1' }]);

    const fileErrors = within(section).getByRole('heading', { name: 'File errors' }).parentElement as HTMLElement;
    expect(within(fileErrors).getByText('Could not read the file')).toBeInTheDocument();
    expect(within(fileErrors).getByText('lofty: unexpected end of stream at byte 4096')).toBeInTheDocument();

    const sources = within(within(section).getByRole('heading', { name: 'Sources' }).parentElement as HTMLElement).getAllByRole('listitem');
    expect(sources).toHaveLength(4);
    expect(within(sources[0]!).getByText('MusicBrainz')).toBeInTheDocument();
    expect(within(sources[0]!).getByText('Failed')).toBeInTheDocument();
    expect(within(sources[0]!).getByText('HTTP 503 from musicbrainz.org')).toBeInTheDocument();
    expect(within(sources[0]!).getByText('The catalog is limiting requests. Try again later')).toBeInTheDocument();
    expect(within(sources[1]!).getByText('No match')).toBeInTheDocument();
    expect(within(sources[2]!).getByText('Found data')).toBeInTheDocument();
    expect(within(sources[2]!).getByText('Fields: Title, Cover art')).toBeInTheDocument();
    expect(within(sources[2]!).getByText('Cover art')).toBeInTheDocument();
    expect(within(sources[2]!).getByText('cover answered 404')).toBeInTheDocument();
    expect(within(sources[3]!).getByText('Not asked')).toBeInTheDocument();
    expect(section.querySelector('[title]')).toBeNull();
  });

  it('does not say again what the outcome already says', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
      fileDetails: { 'job-1/row-1': details },
    });

    const panel = await openRow(user, 'View a.flac');
    const discogs = (await panel.findAllByRole('listitem')).find((item) => within(item).queryByText('Discogs') !== null) as HTMLElement;
    expect(within(discogs).getAllByText(/No match/)).toHaveLength(1);
  });

  it('shows why the file could not be read even when the viewer cannot open it', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'scan', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
      viewerFailures: { [file.id]: new ApiError(500, 'internal', 'broken') },
      fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'read', message: 'permission denied (os error 13)' }], sources: [] } },
    });

    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('The file details could not be loaded.')).toBeInTheDocument();
    expect(await panel.findByText('permission denied (os error 13)')).toBeInTheDocument();
    expect(panel.getByText('Could not read the file')).toBeInTheDocument();
  });

  it('puts the run and its diagnostics above the player and the scan control', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
      viewerFailures: { [file.id]: new ApiError(500, 'internal', 'broken') },
      fileDetails: { 'job-1/row-1': details },
    });

    const panel = await openRow(user, 'View a.flac');
    const diagnostics = await panel.findByRole('region', { name: 'Why this result' });
    const failure = await panel.findByText('The file details could not be loaded.');
    const scan = panel.getByRole('button', { name: 'Scan file' });
    const before = (first: Element, second: Element) => Boolean(first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING);
    expect(before(diagnostics, failure)).toBe(true);
    expect(before(diagnostics, scan)).toBe(true);
  });

  it('says nothing was recorded for a failure or a tagging result, and stays quiet for an ordinary success', async () => {
    const user = userEvent.setup();
    const success: Partial<FileResult> = { status: 'updated', reason: null, missing: [], path: file.path, actual_path: file.path };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'rename', updated: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, success)] },
    });
    const panel = await openRow(user, 'View a.flac');
    await panel.findByRole('button', { name: 'Scan file' });
    await waitFor(() => expect(panel.queryByRole('status', { name: 'Loading details' })).not.toBeInTheDocument());
    expect(panel.queryByText('No further details were recorded for this result.')).not.toBeInTheDocument();
  });

  it('shows the empty note for a failed result', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'rename', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
    });
    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('No further details were recorded for this result.')).toBeInTheDocument();
  });

  it('uses the same row for a record of a file that is gone', async () => {
    const user = userEvent.setup();
    const { detailRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'scan', failed: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: null, file_id: null }, failedRead)] },
      fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'write', message: 'No space left on device' }], sources: [] } },
    });

    const panel = await openRow(user, 'Show what the job recorded for a.flac');
    expect(await panel.findByText('Could not write the file')).toBeInTheDocument();
    expect(panel.getByText('No space left on device')).toBeInTheDocument();
    expect(detailRequests).toEqual([{ jobId: 'job-1', rowId: 'row-1' }]);
  });

  it('asks nothing for a library file, which has no run', async () => {
    const user = userEvent.setup();
    const { detailRequests } = renderApp('/', { files: [file] });
    await openRow(user, 'View a.flac');
    expect(await screen.findByRole('complementary', { name: 'Inspector' })).toBeInTheDocument();
    expect(detailRequests).toEqual([]);
  });

  it('says so when the details cannot be loaded and loads them again on request', async () => {
    const user = userEvent.setup();
    const state: Partial<FakeApiState> = {
      jobs: [makeJob({ kind: 'tag', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
      viewerFiles: { [file.id]: viewer },
      fileDetails: { 'job-1/row-1': new ApiError(500, 'internal', 'broken') },
    };
    const { detailRequests } = renderApp('/jobs/job-1', state);

    const panel = await openRow(user, 'View a.flac');
    const alert = (await panel.findByText('Could not load the details of this result.')).closest('[role="alert"]') as HTMLElement;
    (state.fileDetails as Record<string, JobFileDetails | Error>)['job-1/row-1'] = { file_errors: [], sources: [] };
    await user.click(within(alert).getByRole('button', { name: 'Try again' }));
    expect(await panel.findByText('No further details were recorded for this result.')).toBeInTheDocument();
    expect(detailRequests).toHaveLength(2);
  });

  it('labels the layout in the chosen language', async () => {
    await appI18n.changeLanguage('zh-CN');
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
      fileDetails: { 'job-1/row-1': details },
    });

    await user.click(await screen.findByRole('button', { name: appI18n.t('viewer.open', { name: 'a.flac' }) }));
    const section = await screen.findByRole('region', { name: '结果原因' });
    expect(within(section).getByText('无法读取文件')).toBeInTheDocument();
    expect(within(section).getByText('lofty: unexpected end of stream at byte 4096')).toBeInTheDocument();
    await waitFor(() => expect(within(section).getAllByText('失败').length).toBeGreaterThan(0));
  });
});
