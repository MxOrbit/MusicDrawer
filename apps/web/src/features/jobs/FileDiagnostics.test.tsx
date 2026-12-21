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
    { catalog: 'qqmusic', outcome: 'failed', fields: [], reason: 'catalog_rate_limited', errors: [{ field: null, message: 'HTTP 503 while looking up QQ Music' }] },
    { catalog: 'discogs', outcome: 'no_match', fields: [], reason: 'no_match', errors: [] },
    {
      catalog: 'musicbrainz', outcome: 'found', fields: ['title', 'artwork', 'lyrics'], reason: null,
      field_providers: { artwork: 'cover_art', lyrics: 'lrclib' },
      errors: [{ field: 'artwork', message: 'cover answered 404' }],
      usage: { cache_hits: 1, network_requests: 2, shared_requests: 3, associations: 1 },
    },
    { catalog: 'kugou', outcome: 'not_queried', fields: [], reason: null, errors: [] },
  ],
};

async function openRow(user: ReturnType<typeof userEvent.setup>, name: string) {
  await user.click(await screen.findByRole('button', { name }));
  const inspector = await screen.findByRole('complementary', { name: 'Inspector' });
  await waitFor(() => expect(inspector).toBeVisible());
  return within(inspector);
}

afterEach(async () => {
  await appI18n.changeLanguage('en');
});

describe('why a job result came out as it did', () => {
  beforeEach(() => window.localStorage.clear());

  it('shows the prepared and confirmed deletion counts in a running archive job', async () => {
    const user = userEvent.setup();
    const loser = 'Inbox/Other/song.wav';
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', state: 'running', updated: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, {
        path: file.path, actual_path: file.path, status: 'updated',
      })] },
      fileDetails: {
        'job-1/row-1': {
          sources: [], file_errors: [],
          archive_deletion_previews: [{
            path: loser,
            prepared: { exclusive_lyrics: 1, managed_links: 2 },
            removed: { exclusive_lyrics: 0, managed_links: 0 },
          }],
        },
      },
    });

    const panel = await openRow(user, 'View a.flac');
    const preview = within(await panel.findByRole('table', { name: `/${loser}` }));
    expect(preview.getByRole('columnheader', { name: 'Verified at preparation' })).toBeVisible();
    expect(preview.getByRole('columnheader', { name: 'Confirmed removed' })).toBeVisible();
    expect(within(preview.getByRole('row', { name: 'Exclusive lyric files 1 0' })).getAllByRole('cell'))
      .toHaveLength(2);
    expect(preview.getByRole('row', { name: 'Verified managed links 2 0' })).toBeVisible();
  });

  it('shows confirmed copy and link targets separately from skipped attachments', async () => {
    const user = userEvent.setup();
    const copy = 'Albums/Record/song.wav';
    const link = 'Aliases/song.wav';
    const current = makeFile(1, { path: 'Inbox/song.wav' });
    const linkedLyric = { source: 'Inbox/song.lrc', target: 'Aliases/song.lrc', action: 'linked' as const };
    const skippedCover = { source: 'Inbox/cover.jpg', target: 'Albums/Record/cover.jpg', action: 'skipped' as const };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', updated: 1 })],
      files: [current],
      items: { 'job-1': [makeJobFile(1, { current }, {
        path: current.path, actual_path: current.path, status: 'updated', copies: [copy], links: [link],
      })] },
      fileDetails: { 'job-1/row-1': { sources: [], file_errors: [], copies: [copy], attachments: [linkedLyric, skippedCover] } },
    });
    const panel = await openRow(user, 'View song.wav');
    const details = within(await panel.findByRole('region', { name: appI18n.t('diagnostics.title') }));
    expect(details.getByText(appI18n.t('files.linkedAs')).nextElementSibling).toHaveTextContent(`/${link}`);
    expect(details.getByText(appI18n.t('diagnostics.copies')).nextElementSibling).toHaveTextContent(`/${copy}`);
    expect(panel.getAllByText(`/${copy}`, { exact: true })).toHaveLength(1);
    expect(details.getByText(appI18n.t('musicArchive.attachmentLinked'), { exact: true })).toBeVisible();
    expect(details.getByText(linkedLyric.target, { exact: true })).toBeVisible();
    expect(details.getByText(appI18n.t('musicArchive.attachmentSkipped'), { exact: true })).toBeVisible();
    expect(details.getByText(skippedCover.target, { exact: true })).toBeVisible();
  });

  it.each([
    ['disambiguate', 'updated', 'album_disambiguated', 'different_release', 'The original destination name is already used by a different release.'],
    ['merge', 'updated', 'album_merged', 'same_release', 'The destination contains tracks from the same release.'],
    ['cycle', 'skipped', 'album_dependency_cycle', 'dependency_cycle', 'Each folder in the cycle needs another folder in the same job to move first.'],
  ] as const)('shows the %s destination with the recorded cause (%s)', async (action, status, reason, cause, explanation) => {
    const user = userEvent.setup();
    const moved = status === 'updated';
    const source = 'Inbox/Original name';
    const proposed = 'Albums/Greatest Hits';
    const target = 'Albums/Greatest Hits - Band';
    const current = makeFile(1, { path: moved ? `${target}/CD1/a.flac` : `${source}/a.flac` });
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music' })],
      files: [current],
      items: { 'job-1': [makeJobFile(1, { current }, {
        status,
        reason,
        path: `${source}/a.flac`, actual_path: current.path, missing: [],
      })] },
      fileDetails: { 'job-1/row-1': { file_errors: [], sources: [], album_plan: {
        source, proposed, target, action, cause, ...(moved ? {} : { retained: ['notes.txt'] }),
      } } },
    });

    const panel = await openRow(user, 'View a.flac');
    const plan = within(await panel.findByRole('region', { name: 'Why this result' }));
    expect(plan.getByRole('heading', { name: 'Album folder decision' })).toBeInTheDocument();
    expect(plan.getByText(explanation)).toBeInTheDocument();
    expect(plan.getByText('Source album folder').nextElementSibling).toHaveTextContent(`/${source}`);
    expect(plan.getByText('Proposed album folder').nextElementSibling).toHaveTextContent(`/${proposed}`);
    expect(plan.getByText(moved ? 'Actual album folder' : 'Planned album folder').nextElementSibling).toHaveTextContent(`/${target}`);
    expect(plan.queryByText(moved ? 'Planned album folder' : 'Actual album folder')).not.toBeInTheDocument();
    if (!moved) expect(plan.getByRole('listitem')).toHaveTextContent('notes.txt');
  });

  it('shows overlapping merge, partial archive and collision outcomes and opens duplicate settings for the album', async () => {
    const user = userEvent.setup();
    const source = 'Inbox/Record';
    const target = 'Library/Record';
    const current = makeFile(1, { path: `${target}/CD1/Track (2).flac` });
    const { created } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music' })],
      items: { 'job-1': [
        makeJobFile(1, { current }, {
          path: `${source}/CD1/Track.flac`, actual_path: current.path,
          status: 'updated', reason: 'album_merged', other_reasons: ['album_collision_kept', 'album_partial'],
        }),
        makeJobFile(2, {}, { status: 'updated', reason: 'album_merged' }),
      ] },
      fileDetails: { 'job-1/row-1': {
        file_errors: [], sources: [], collision_kept: true, partial_album: true,
        album_plan: { source, proposed: target, target, action: 'merge', cause: 'same_release' },
        attachments: [
          { source: `${source}/CD1/Track.lrc`, target: `${target}/CD1/Track (2).lrc`, action: 'renamed' },
          { source: `${source}/cover.jpg`, target: `${target}/cover.jpg`, action: 'failed', message: 'Permission denied (os error 13)' },
        ],
      } },
    });
    const reason = await screen.findByRole('combobox', { name: 'Filter by reason' });
    expect(await within(reason).findByRole('option', { name: 'Merged into an existing album (2)' })).toBeInTheDocument();
    expect(within(reason).getByRole('option', { name: 'Same-name tracks kept (1)' })).toBeInTheDocument();
    expect(within(reason).getByRole('option', { name: 'Album partially archived (1)' })).toBeInTheDocument();
    await user.selectOptions(reason, 'album_collision_kept');
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument());

    const panel = await openRow(user, 'View Track (2).flac');
    const attachments = within(await panel.findByRole('region', { name: 'Attachments' }));
    expect(attachments.getByText('Kept under a new name')).toBeInTheDocument();
    expect(attachments.getByText(`${target}/CD1/Track (2).lrc`)).toBeInTheDocument();
    expect(attachments.getByText(`${source}/cover.jpg`)).toBeInTheDocument();
    expect(attachments.getByText('Permission denied (os error 13)')).toBeInTheDocument();
    expect(panel.getByText(/Check the paths and details below for unfinished work/)).toBeInTheDocument();

    await user.click(panel.getByRole('button', { name: 'Find duplicates in this target folder…' }));
    expect(panel.getByRole('textbox', { name: 'Folder' })).toHaveValue(`/${target}`);
    expect(created).toEqual([]);
    await user.click(panel.getByRole('button', { name: 'Start duplicate scan' }));
    await waitFor(() => expect(created).toMatchObject([{ kind: 'find_duplicates', directory: target, duplicates: { include_weak: false } }]));
  });

  it.each([
    ['updated', 'album_attachments_recovered', 'Remaining album attachments recovered', 'moved'],
    ['failed', 'album_attachment_failed', 'Album attachment could not be processed', 'failed'],
  ] as const)('displays a standalone attachment recovery record (%s)', async (status, reason, label, action) => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', [status]: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: null, file_id: null }, {
        path: 'Inbox/Record', actual_path: status === 'updated' ? 'Library/Record' : '', reason, status,
      })] },
      fileDetails: { 'job-1/row-1': {
        file_errors: [], sources: [],
        attachments: [{ source: 'Inbox/Record/booklet.pdf', target: 'Library/Record/booklet.pdf', action }],
      } },
    });
    expect(await within(screen.getByRole('main')).findByText('1 result')).toBeVisible();
    expect(screen.queryByText('1 file processed')).not.toBeInTheDocument();
    const panel = await openRow(user, 'Show what the job recorded for Record');
    expect(panel.getByText(label)).toBeInTheDocument();
    expect(panel.queryByText(/The job could not identify this file/)).not.toBeInTheDocument();
    const attachments = within(await panel.findByRole('region', { name: 'Attachments' }));
    expect(attachments.getByText('Inbox/Record/booklet.pdf')).toBeInTheDocument();
    expect(attachments.getByText('Library/Record/booklet.pdf')).toBeInTheDocument();
  });

  it('opens both album folders when a previously archived track cannot be verified', async () => {
    const user = userEvent.setup();
    const message = 'Verify original group inputs at "Inbox/Record" before moving attachments to "Albums/B & C" · Missing planned group output "Albums/B & C/Intro.wav"';
    const { api } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: null, file_id: null }, {
        path: 'Inbox/Record', actual_path: '', reason: 'album_attachment_failed', status: 'failed',
      })] },
      fileDetails: { 'job-1/row-1': {
        file_errors: [], sources: [],
        attachments: [{ source: 'Inbox/Record', target: 'Inbox/Record', action: 'retained', message }],
      } },
    });
    const snapshot = { source: 'Inbox/Record', tracks: ['Albums/B & C/Intro.wav'], revision: 'first' };
    api.inspectArchive = async () => snapshot;
    const confirmations: unknown[] = [];
    api.confirmArchive = async (...args) => { confirmations.push(args); };
    const panel = await openRow(user, 'Show what the job recorded for Record');
    const attachments = within(await panel.findByRole('region', { name: 'Attachments' }));
    expect(attachments.getByRole('link', { name: 'Inbox/Record' })).toHaveAttribute('href', '/?dir=Inbox%2FRecord');
    expect(attachments.getByRole('link', { name: 'Open Albums/B & C' })).toHaveAttribute('href', '/?dir=Albums%2FB%20%26%20C');
    expect(attachments.getByText(appI18n.t('diagnostics.trackUnverified'))).toBeVisible();
    expect(attachments.getByText('"Albums/B & C/Intro.wav"')).toBeVisible();
    expect(attachments.getByText(message)).not.toBeVisible();
    expect(panel.queryByText(appI18n.t('diagnostics.noCause'))).not.toBeInTheDocument();
    const close = await panel.findByRole('button', { name: appI18n.t('diagnostics.closeArchive') });
    expect(close).toBeDisabled();
    expect(confirmations).toEqual([]);
    await user.click(panel.getByRole('checkbox', { name: appI18n.t('diagnostics.tracksChecked') }));
    await user.click(close);
    expect(await panel.findByText(appI18n.t('diagnostics.archiveClosed'))).toBeVisible();
    expect(confirmations).toEqual([['job-1', 'row-1', snapshot]]);
  });

  it.each(['details.copies', 'result.copies', 'result.links'] as const)('restores distinct confirmed album plans using %s', async (evidence) => {
    const albumPlan = { source: 'Inbox', proposed: 'Albums/Main', target: 'Albums/Main', action: 'join', cause: 'same_release' } as const;
    const other = { source: 'Inbox', proposed: 'Albums/Extra', target: 'Albums/Extra - Band', action: 'disambiguate', cause: 'occupied' } as const;
    const nested = { ...other, proposed: 'Albums', target: 'Albums' };
    const current = makeFile(1, { path: `${albumPlan.target}/a.flac` });
    const copyOrLink = `${other.target}/a.flac`;
    const failure = 'Could not publish a different requested placement';
    const failed = evidence !== 'details.copies';
    renderApp('/jobs/job-1?file=row-1', {
      jobs: [makeJob({ kind: 'archive_music' })],
      files: [current],
      items: { 'job-1': [makeJobFile(1, { current }, {
        path: 'Inbox/a.flac', actual_path: current.path, status: failed ? 'failed' : 'updated',
        reason: failed ? 'album_copy_failed' : 'album_joined', other_reasons: ['album_disambiguated'], missing: [],
        copies: evidence === 'result.copies' ? [copyOrLink] : [],
        links: evidence === 'result.links' ? [copyOrLink] : [],
      })] },
      fileDetails: { 'job-1/row-1': {
        file_errors: failed ? [{ stage: evidence === 'result.links' ? 'link' : 'copy', message: failure }] : [],
        sources: [], album_plan: albumPlan, other_album_plans: [albumPlan, other, other, nested],
        copies: evidence === 'details.copies' ? [copyOrLink] : [],
      } },
    });

    const panel = within(await screen.findByRole('complementary', { name: 'Inspector' }));
    const plan = within(await panel.findByRole('region', { name: 'Why this result' }));
    expect(plan.getAllByRole('heading', { name: 'Album folder decision' })).toHaveLength(3);
    expect(plan.getByText(`/${other.target}`, { exact: true }).previousElementSibling).toHaveTextContent('Actual album folder');
    expect(plan.getByText(`/${other.proposed}`, { exact: true }).previousElementSibling).toHaveTextContent('Proposed album folder');
    expect(plan.getAllByText('Album folder name adjusted')).toHaveLength(1);
    const unverified = plan.getByText('Planned album folder');
    expect(unverified.nextElementSibling).toHaveTextContent(/^\/Albums$/);
    if (failed) expect(plan.getByText(failure)).toBeInTheDocument();
  });

  it('asks for the details only when the file panel opens and shows the file error and every source', async () => {
    const user = userEvent.setup();
    const { detailRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, { ...failedRead, updated_fields: ['title', 'lyrics'] })] },
      fileDetails: { 'job-1/row-1': details },
    });

    await screen.findByRole('button', { name: 'View a.flac' });
    expect(detailRequests).toEqual([]);

    const panel = await openRow(user, 'View a.flac');
    const section = await panel.findByRole('region', { name: 'Why this result' });
    expect(detailRequests).toEqual([{ jobId: 'job-1', rowId: 'row-1' }]);

    const fileErrors = within(section).getByRole('heading', { name: 'File errors' }).parentElement as HTMLElement;
    expect(within(fileErrors).getByText('Reading')).toBeInTheDocument();
    expect(within(fileErrors).getByText('lofty: unexpected end of stream at byte 4096')).toBeInTheDocument();

    const sources = within(within(section).getByRole('heading', { name: 'Sources' }).parentElement as HTMLElement).getAllByRole('listitem');
    expect(sources).toHaveLength(4);
    expect(within(sources[0]!).getByText('QQ Music')).toBeInTheDocument();
    expect(within(sources[0]!).getByText('Failed')).toBeInTheDocument();
    expect(within(sources[0]!).getByText('HTTP 503 while looking up QQ Music')).toBeInTheDocument();
    expect(within(sources[0]!).getByText('The catalog is limiting requests. Try again later')).toBeInTheDocument();
    expect(within(sources[1]!).getByText('No match')).toBeInTheDocument();
    expect(within(sources[2]!).getByText('Found data')).toBeInTheDocument();
    const found = within(sources[2]!);
    expect(found.getByText('MusicBrainz')).toBeInTheDocument();
    expect(found.getByText('Contributed fields: Title, Cover art (Cover Art Archive), Lyrics (LRCLIB)')).toBeInTheDocument();
    expect(found.getByText('Written fields: Title, Lyrics (LRCLIB)')).toBeInTheDocument();
    expect(found.getByText('Network requests').nextElementSibling).toHaveTextContent(/^2$/);
    expect(found.getByText('Cache hits').nextElementSibling).toHaveTextContent(/^1$/);
    expect(found.getByText('In-flight requests shared').nextElementSibling).toHaveTextContent(/^3$/);
    expect(found.getByText('Source associations reused').nextElementSibling).toHaveTextContent(/^1$/);
    expect(within(sources[2]!).getByText('Cover art')).toBeInTheDocument();
    expect(within(sources[2]!).getByText('cover answered 404')).toBeInTheDocument();
    expect(within(sources[3]!).getByText('Not asked')).toBeInTheDocument();
    expect(within(sources[1]!).getByText('Lookup counts were not recorded.')).toBeInTheDocument();
    expect(within(sources[3]!).queryByText('Lookup counts were not recorded.')).not.toBeInTheDocument();
    expect(section.querySelector('[title]')).toBeNull();
  });

  it('shows actual match confidence and why other sources did not contribute', async () => {
    const user = userEvent.setup();
    const sources: JobFileDetails['sources'] = [
      { catalog: 'musicbrainz', outcome: 'found', fields: ['album_artist'], errors: [], confidence: 'manual' },
      { catalog: 'discogs', outcome: 'no_match', fields: [], errors: [], confidence: 'strict', reason: 'different_release' },
      { catalog: 'qqmusic', outcome: 'no_match', fields: [], errors: [], confidence: 'relaxed', reason: 'strict_match_required' },
      { catalog: 'kugou', outcome: 'not_queried', fields: [], errors: [], reason: 'relaxed_release_locked' },
      { catalog: 'migu', outcome: 'not_queried', fields: [], errors: [], reason: 'album_info_complete' },
      { catalog: 'netease', outcome: 'not_queried', fields: [], errors: [], reason: 'album_lookup_disabled' },
    ];
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music' })],
      items: { 'job-1': [makeJobFile(1, { current: file }, { status: 'updated' })] },
      fileDetails: { 'job-1/row-1': { file_errors: [], sources } },
    });

    const panel = await openRow(user, 'View a.flac');
    const heading = await panel.findByRole('heading', { name: 'Album lookup sources' });
    expect(panel.getByText(/Each lookup is for the whole album/)).toBeVisible();
    expect(panel.queryByText(/Written fields:/)).not.toBeInTheDocument();
    const rows = within(heading.parentElement as HTMLElement).getAllByRole('listitem');
    expect(rows).toHaveLength(sources.length);
    sources.forEach(({ confidence, reason }, index) => {
      const row = within(rows[index]!);
      if (confidence) expect(row.getByText(appI18n.t(`diagnostics.confidence.${confidence}`))).toBeInTheDocument();
      if (reason) expect(row.getByText(appI18n.t(`reasons.${reason}`))).toBeInTheDocument();
    });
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

  it('shows the manually chosen release fields without attributing preview requests to the refine job', async () => {
    const user = userEvent.setup();
    const sources: JobFileDetails['sources'] = [{
      catalog: 'musicbrainz', outcome: 'found', confidence: 'manual', fields: ['title', 'album'], errors: [],
    }];
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'refine' })],
      items: { 'job-1': [makeJobFile(1, { current: file }, { status: 'updated', updated_fields: ['album'] })] },
      fileDetails: { 'job-1/row-1': { file_errors: [], sources } },
    });

    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('Manually confirmed')).toBeVisible();
    expect(panel.getByText('Contributed fields: Title, Album')).toBeVisible();
    expect(panel.getByText('Written fields: Album')).toBeVisible();
    expect(panel.queryByText('Network requests')).not.toBeInTheDocument();
    expect(panel.queryByText('Lookup counts were not recorded.')).not.toBeInTheDocument();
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
    expect(panel.getByText('Reading')).toBeInTheDocument();
  });

  it('puts the run and its diagnostics above the player', async () => {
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
    const before = (first: Element, second: Element) => Boolean(first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING);
    expect(before(diagnostics, failure)).toBe(true);
  });

  it('stays quiet for a successful archive without diagnostics', async () => {
    const user = userEvent.setup();
    const success: Partial<FileResult> = { status: 'updated', reason: null, missing: [], path: file.path, actual_path: file.path };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', updated: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, success)] },
    });
    const panel = await openRow(user, 'View a.flac');
    await panel.findByText('Intro');
    await waitFor(() => expect(panel.queryByRole('status', { name: 'Loading details' })).not.toBeInTheDocument());
    expect(panel.queryByText(/No cause was recorded/)).not.toBeInTheDocument();
  });

  it('stays quiet for a tagging result that succeeded with nothing recorded', async () => {
    const user = userEvent.setup();
    const success: Partial<FileResult> = { status: 'updated', reason: null, missing: [], path: file.path, actual_path: file.path };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', updated: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, success)] },
    });
    const panel = await openRow(user, 'View a.flac');
    await panel.findByText('Intro');
    await waitFor(() => expect(panel.queryByRole('status', { name: 'Loading details' })).not.toBeInTheDocument());
    expect(panel.queryByText(/No cause was recorded/)).not.toBeInTheDocument();
  });

  it('shows the empty note for a failed result', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, failedRead)] },
    });
    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('No cause was recorded for this failed result.')).toBeInTheDocument();
  });

  it('names the stage of every kind of job error', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, { ...failedRead, reason: 'album_archive_failed' })] },
      fileDetails: {
        'job-1/row-1': {
          file_errors: [{ stage: 'move', message: 'rename Inbox/a.flac to Library/a.flac: Permission denied (os error 13)' }],
          sources: [],
        },
      },
    });
    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('Moving')).toBeInTheDocument();
    expect(panel.getByText('rename Inbox/a.flac to Library/a.flac: Permission denied (os error 13)')).toBeInTheDocument();
    expect(panel.queryByText(/No cause was recorded/)).not.toBeInTheDocument();
  });

  it.each([
    ['Directory ancestry no longer matches the archive checkpoint', 'folderUnverified'],
    ['Conflicting music at "Other Album"', 'albumUnverified'],
  ] as const)('explains a blocked archive and keeps the original details for %s', async (cause, key) => {
    const user = userEvent.setup();
    const message = `Cannot reuse "Album" before its previous album's attachments have been secured: ${cause}`;
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, { ...failedRead, reason: 'album_archive_conflict' })] },
      fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'plan', message }], sources: [] } },
    });
    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText(appI18n.t('diagnostics.archiveBlocked'))).toBeVisible();
    expect(panel.getByText('"Album"')).toBeVisible();
    expect(panel.getByText(appI18n.t(`diagnostics.${key}`))).toBeVisible();
    if (key === 'albumUnverified') expect(panel.getByText('"Other Album"')).toBeVisible();
    expect(panel.getByText(message)).not.toBeVisible();
    await user.click(panel.getByText('Technical details'));
    expect(panel.getByText(message)).toBeVisible();
  });

  it('shows the recorded cause of a skipped result too', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', skipped: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, { ...failedRead, status: 'skipped', reason: 'destination_exists' })] },
      fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'plan', message: 'Library/Album already holds other files' }], sources: [] } },
    });
    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('Planning')).toBeInTheDocument();
    expect(panel.getByText('Library/Album already holds other files')).toBeInTheDocument();
  });

  it.each([
    {
      status: 'failed' as const,
      reason: 'lyrics_conflict',
      evidence: { archive_conflicting_paths: ['Inbox/a.LRC', 'Inbox/a.lrc'] },
      paths: ['Inbox/a.LRC', 'Inbox/a.lrc'],
    },
    {
      status: 'skipped' as const,
      reason: 'archive_dependency_failed',
      evidence: { archive_blocked_by: ['Inbox/b.flac'] },
      paths: ['Inbox/b.flac'],
    },
  ])('lists the archive evidence for $reason', async ({ status, reason, evidence, paths }) => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 1, skipped: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, { ...failedRead, status, reason })] },
      fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'read', message: 'Archive evidence unavailable' }], sources: [], ...evidence } },
    });
    const panel = await openRow(user, 'View a.flac');
    for (const path of paths) {
      expect(await panel.findByText(path)).toBeInTheDocument();
    }
  });

  it('opens the exact blocking result and recorded attempts without leaving the filtered view', async () => {
    const user = userEvent.setup();
    const root = makeFile(2, { path: 'Inbox/root.flac' });
    const intermediate = 'Inbox/dependency.flac';
    const { detailRequests } = renderApp('/jobs/job-1?step=chosen', {
      jobs: [makeJob({ kind: 'archive_music', result: 'partially_failed' })],
      items: { 'job-1': [
        makeJobFile(1, { current: file }, { ...failedRead, reason: 'archive_dependency_failed', status: 'skipped' }),
        makeJobFile(2, { current: root }, { reason: 'read_failed', status: 'failed', missing: [] }),
        makeJobFile(3, { current: null, file_id: null }, { path: intermediate, reason: 'archive_dependency_failed', missing: [] }),
      ] },
      attempts: { 'job-1': [{ number: 2, reason: 'manual_resume', started_at: Date.UTC(2026, 11, 17, 9) }] },
      fileDetails: {
        'job-1/row-1': {
          file_errors: [], sources: [],
          archive_conflicting_paths: ['Inbox/a.LRC'],
          archive_blocked_by: [intermediate],
          archive_root_causes: [{ path: intermediate, row_id: 'row-3' }],
        },
        'job-1/row-3': {
          file_errors: [], sources: [],
          archive_blocked_by: [root.path],
          archive_root_causes: [{ path: root.path, row_id: 'row-2', file_id: root.id }],
        },
        'job-1/row-2': { file_errors: [{ stage: 'read', message: 'Permission denied on the root result' }], sources: [] },
      },
    });
    const issues = await screen.findByRole('combobox', { name: 'Filter by issue' });
    await user.selectOptions(issues, 'blocked');
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View root.flac' })).not.toBeInTheDocument());
    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('Inbox/a.LRC')).toBeVisible();
    await user.click(await panel.findByText(intermediate));
    await user.click(await panel.findByText(root.path));
    expect(await panel.findByText('Permission denied on the root result')).toBeVisible();
    expect(detailRequests.at(-1)).toEqual({ jobId: 'job-1', rowId: 'row-2' });
    expect(issues).toHaveValue('blocked');
    expect(new URLSearchParams(window.location.search).get('step')).toBe('chosen');
    expect(new URLSearchParams(window.location.search).get('file')).toBe('row-1');

    await user.click(panel.getByText('Run attempts'));
    expect(await panel.findByText(appI18n.t('workflow.attemptNumber', { number: 2 }))).toBeVisible();
  });

  it('shows why a whole job failed on its page', async () => {
    const failure = { stage: 'discover' as const, message: 'open /music/Inbox: No such file or directory (os error 2)' };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', state: 'finished', result: 'failed', reason: 'directory_unavailable', failure })],
      items: { 'job-1': [] },
    });
    const alert = await screen.findByRole('alert', { name: 'Job failed' });
    expect(within(alert).getByText('Finding files')).toBeInTheDocument();
    expect(within(alert).getByText(failure.message)).toBeInTheDocument();
  });

  it('says plainly when a failed job kept no cause', async () => {
    renderApp('/jobs/job-1', { jobs: [makeJob({ kind: 'archive_music', state: 'finished', result: 'failed' })], items: { 'job-1': [] } });
    const alert = await screen.findByRole('alert', { name: 'Job failed' });
    expect(within(alert).getByText('No cause was recorded for this job.')).toBeInTheDocument();
  });

  it('uses the same row for a record of a file that is gone', async () => {
    const user = userEvent.setup();
    const { detailRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'scan', failed: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: null, file_id: null }, failedRead)] },
      fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'write', message: 'No space left on device' }], sources: [] } },
    });

    const panel = await openRow(user, 'Show what the job recorded for a.flac');
    expect(await panel.findByText('Writing')).toBeInTheDocument();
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
    expect(await panel.findByText('No cause was recorded for this failed result.')).toBeInTheDocument();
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
    expect(within(section).getByText('读取')).toBeInTheDocument();
    expect(within(section).getByText('lofty: unexpected end of stream at byte 4096')).toBeInTheDocument();
    await waitFor(() => expect(within(section).getAllByText('失败').length).toBeGreaterThan(0));
  });
});

describe('a whole-job failure beside the job page', () => {
  it('warns about the latest error of a running job that retries, once, and not as a failure', async () => {
    const user = userEvent.setup();
    const failure = { stage: 'run' as const, message: 'database is locked' };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', state: 'running', failure })],
      items: { 'job-1': [] },
    });
    const warning = await screen.findByRole('status', { name: 'Latest error' });
    expect(within(warning).getByText('The job retries unfinished work automatically.')).toBeInTheDocument();
    expect(within(warning).getByText('Running')).toBeInTheDocument();
    expect(screen.queryByRole('alert', { name: 'Job failed' })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Details' }));
    await screen.findByRole('complementary', { name: 'Inspector' });
    expect(screen.getAllByText('database is locked')).toHaveLength(1);
  });

  it('shows no warning once the job has completed', async () => {
    renderApp('/jobs/job-1', { jobs: [makeJob({ kind: 'scan', state: 'finished' })], items: { 'job-1': [] } });
    await screen.findByRole('button', { name: 'Details' });
    expect(screen.queryByText('Latest error')).not.toBeInTheDocument();
    expect(screen.queryByRole('status', { name: 'Latest error' })).not.toBeInTheDocument();
  });

  it('appears once when the job page and its details panel are both open', async () => {
    const user = userEvent.setup();
    const failure = { stage: 'discover' as const, message: 'open /music/Inbox: No such file or directory (os error 2)' };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', state: 'finished', result: 'failed', reason: 'directory_unavailable', failure })],
      items: { 'job-1': [] },
    });
    await screen.findByRole('alert', { name: 'Job failed' });
    await user.click(screen.getByRole('button', { name: 'Details' }));
    await screen.findByRole('complementary', { name: 'Inspector' });
    expect(screen.getAllByText(failure.message)).toHaveLength(1);
  });
});

describe('a per-file skip for an unavailable folder', () => {
  it('names the reason on a music archive result in English and Chinese', async () => {
    const skipped: Partial<FileResult> = { status: 'skipped', reason: 'directory_unavailable', missing: [], path: file.path, actual_path: file.path };
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', skipped: 1 })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, skipped)] },
      fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'plan', message: 'Library/Album: No such file or directory (os error 2)' }], sources: [] } },
    });
    const panel = await openRow(user, 'View a.flac');
    expect(await panel.findByText('Library/Album: No such file or directory (os error 2)')).toBeInTheDocument();
    expect(screen.getAllByText('The folder is unavailable').length).toBeGreaterThan(0);
    expect(screen.queryByText(/directory_unavailable/)).not.toBeInTheDocument();
    await appI18n.loadLanguages('zh-CN');
    expect(appI18n.t('reasons.directory_unavailable', { lng: 'zh-CN' })).toBe('此文件夹不可用。');
  });
});
