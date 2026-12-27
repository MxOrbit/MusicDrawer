import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import { ApiError } from '../../api/errors';
import type { DuplicateEvidence } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { makeGroup } from '../../test/duplicates';
import { createFakeApi, makeItem, makeJob } from '../../test/fakeApi';

function renderApp(path: string, state: Parameters<typeof createFakeApi>[0]) {
  window.history.replaceState(null, '', path);
  const fake = createFakeApi(state);
  render(
    <Providers api={fake.api}>
      <App />
    </Providers>,
  );
  return fake;
}

const original = 'Music/Album/01 Song.flac';
const twin = 'Music/Copy/01 Song.flac';
const lossy = 'Music/Phone/Song.mp3';
const timeoutReason = 'File stayed busy until the wait timed out';

const duplicateJob = (includeWeak: boolean) =>
  makeJob({ kind: 'find_duplicates', directory: 'Music', unchanged: 3, duplicates: { include_weak: includeWeak } });

function threeCopies(overrides = {}, thirdMatch: DuplicateEvidence = 'identical_pcm') {
  return makeGroup(
    [original, twin, lossy],
    [
      [original, twin, 'identical_file'],
      [original, lossy, thirdMatch],
    ],
    { id: 'group-1', ...overrides },
  );
}

async function runFromMenu(user: ReturnType<typeof userEvent.setup>, name: string) {
  await user.click(await screen.findByRole('button', { name: 'Run on folder' }));
  await user.click(await screen.findByRole('menuitem', { name, hidden: true }));
}

async function showFiles(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole('radio', { name: 'Files' }));
  return within(await screen.findByRole('list', { name: 'Files' }));
}

function group() {
  return screen.getByRole('article', { name: '01 Song.flac' });
}

describe('duplicate results', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('shows direct evidence and preselects only the copy with a strict match', async () => {
    const { duplicateRequests } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies({}, 'similar_audio')] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    expect(duplicateRequests[0]).toMatchObject({ jobId: 'job-1', match_level: 'all', offset: 0, limit: 20 });
    expect(card.getByText('Recommended to keep')).toBeInTheDocument();
    expect(card.getByRole('checkbox', { name: 'Delete copy 1' })).not.toBeChecked();
    expect(card.getByRole('checkbox', { name: 'Delete copy 2' })).toBeChecked();
    expect(card.getByRole('checkbox', { name: 'Delete copy 3' })).not.toBeChecked();
    expect(card.getAllByText('Copy 1 · Strict · Identical file content')).toHaveLength(1);
    expect(card.getAllByText('Copy 1 · Weak · Similar audio fingerprints')).toHaveLength(1);
    expect(card.getByRole('button', { name: 'Delete 1 selected copy…' })).toBeEnabled();
    expect(card.getByText(/^Keep copy 1 ·/)).toBeVisible();
    expect(screen.getByRole('note')).toHaveTextContent('Transcoding can make a copy appear higher quality.');
  });

  it('shows the supplied recommendation reason and puts that copy first without renumbering', async () => {
    const recommendation = {
      ...threeCopies({ recommended: twin }),
      recommendation_reason: 'valid_lyrics' as const,
    };
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: {},
      duplicates: { 'job-1': [recommendation] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    expect(card.getByText('Keep copy 2 · had valid lyrics')).toBeVisible();
    expect(card.getAllByRole('columnheader').map((header) =>
      within(header).getByRole('checkbox').getAttribute('aria-label'))).toEqual(['Delete copy 2', 'Delete copy 1', 'Delete copy 3']);
    expect(card.getByRole('checkbox', { name: 'Delete copy 1' })).toBeChecked();
    expect(card.getByRole('checkbox', { name: 'Delete copy 3' })).not.toBeChecked();
  });

  it('shows the lyric evidence recorded when the copies were scanned', async () => {
    const group = makeGroup([original, twin], [
      [twin, original, 'identical_pcm'],
    ], { recommended: twin, recommendation_reason: 'valid_lyrics' });
    const files = [
      { ...group.files[0]!, scan_lyrics_bytes: 0, media: { has_cover: false, lyrics_bytes: 1024 } },
      { ...group.files[1]!, scan_lyrics_bytes: 1_025, media: { has_cover: false } },
    ];
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(false)],
      items: {},
      duplicates: { 'job-1': [{ ...group, files }] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    expect(card.getByText('Keep copy 2 · had valid lyrics')).toBeVisible();
    const row = card.getByRole('row', { name: /^Valid lyrics/ });
    expect(within(row).getAllByRole('cell').map((cell) => cell.textContent)).toEqual([
      'At scan time · 1,025 B',
      'At scan time · No matching lyrics',
    ]);
  });

  it('shows unverified lyrics alongside valid lyrics and avoids claiming absence', async () => {
    const group = makeGroup([original, twin, lossy], [
      [original, twin, 'identical_file'],
    ]);
    const files = [
      { ...group.files[0]!, scan_lyrics_bytes: 0, media: { has_cover: false, lyrics_unknown: true } },
      { ...group.files[1]!, scan_lyrics_bytes: 1024, media: { has_cover: false, lyrics_unknown: true } },
    ];
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(false)], items: {}, duplicates: { 'job-1': [{ ...group, files }] },
    });

    const row = await screen.findByRole('row', { name: /^Valid lyrics/ });
    const [unknown, scanned] = within(row).getAllByRole('cell');
    const unverified = appI18n.t('files.lyricsUnknown');
    for (const cell of [unknown, scanned]) expect(cell).toHaveTextContent(unverified);
    expect(within(row).queryByText('No matching lyrics')).not.toBeInTheDocument();
    expect(scanned).toHaveTextContent('At scan time · 1,024 B');
  });

  it('hides the comparison edge hint after scrolling to the last column', async () => {
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(false)],
      items: {},
      duplicates: { 'job-1': [threeCopies()] },
    });
    const table = await screen.findByRole('region', { name: 'Comparison of 3 copies' });
    Object.defineProperties(table, {
      clientWidth: { value: 296 },
      scrollWidth: { value: 600 },
    });
    fireEvent.scroll(table, { target: { scrollLeft: 0 } });
    expect(table.parentElement).toHaveAttribute('data-more-columns');
    fireEvent.scroll(table, { target: { scrollLeft: 304 } });
    expect(table.parentElement).not.toHaveAttribute('data-more-columns');
    fireEvent.scroll(table, { target: { scrollLeft: 0 } });
    expect(table.parentElement).toHaveAttribute('data-more-columns');
  });

  it('shows only the copies of the chosen match level and asks the server for that level', async () => {
    const user = userEvent.setup();
    const { duplicateRequests } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies({}, 'similar_audio')] },
    });

    await screen.findByRole('article', { name: '01 Song.flac' });
    await user.click(screen.getByRole('radio', { name: 'Strict' }));
    await waitFor(() => expect(duplicateRequests.at(-1)).toMatchObject({ match_level: 'strict' }));
    await waitFor(() => expect(screen.queryByRole('checkbox', { name: 'Delete copy 3' })).not.toBeInTheDocument());
    const strict = within(group());
    expect(strict.getByText('2 copies')).toBeInTheDocument();
    expect(strict.getByRole('checkbox', { name: 'Delete copy 2' })).toBeChecked();
    expect(strict.queryByText(/Weak/)).not.toBeInTheDocument();

    await user.click(screen.getByRole('radio', { name: 'Weak' }));
    await waitFor(() => expect(duplicateRequests.at(-1)).toMatchObject({ match_level: 'weak' }));
    await waitFor(() => expect(screen.queryByRole('checkbox', { name: 'Delete copy 2' })).not.toBeInTheDocument());
    const weak = within(group());
    expect(weak.getByRole('checkbox', { name: 'Delete copy 3' })).not.toBeChecked();
    await user.click(weak.getByRole('checkbox', { name: 'Delete copy 3' }));
    expect(weak.getByRole('button', { name: 'Delete 1 selected copy…' })).toBeEnabled();
    expect(weak.getByText('1 other copy in this group does not match at this level and is not shown.')).toBeInTheDocument();
  });

  it('paginates unresolved timeouts within the selected match level', async () => {
    const user = userEvent.setup();
    const timedOut = { deletion_timed_out: true };
    const pair = (id: string, weak: boolean, timeout: boolean) => {
      const paths: [string, string] = [`Music/${id}.flac`, `Backup/${id}.flac`];
      const group = makeGroup(paths, [[...paths, weak ? 'similar_audio' : 'identical_file']], { id });
      return timeout ? { ...group, ...timedOut } : group;
    };
    const groups = [
      ...Array.from({ length: 20 }, (_, index) => pair(`normal-${index}`, false, false)),
      ...Array.from({ length: 21 }, (_, index) => pair(`timed-${index}`, false, true)),
      pair('weak', true, true),
      { ...pair('resolved', false, true), state: 'resolved' as const },
    ];
    const { duplicateRequests } = renderApp('/jobs/job-1?match=strict', {
      jobs: [duplicateJob(true)], items: {}, duplicates: { 'job-1': groups },
    });
    await screen.findByRole('article', { name: 'normal-0.flac' });
    expect(screen.getByText(/Duplicate groups: at least 20/)).toBeVisible();
    await user.click(screen.getByRole('checkbox', { name: timeoutReason }));
    const timed = within(await screen.findByRole('article', { name: 'timed-0.flac' }));
    expect(timed.getByText(timeoutReason)).toBeInTheDocument();
    expect(timed.getByRole('button', { name: 'Delete 1 selected copy…' })).toBeEnabled();
    expect(duplicateRequests.at(-1)).toMatchObject({ match_level: 'strict', timed_out: true, offset: 0 });
    expect(screen.queryByRole('article', { name: 'normal-0.flac' })).not.toBeInTheDocument();
    expect(screen.queryByRole('article', { name: 'timed-20.flac' })).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Load more groups' }));
    expect(await screen.findByRole('article', { name: 'timed-20.flac' })).toBeInTheDocument();
    expect(duplicateRequests.at(-1)).toMatchObject({ match_level: 'strict', timed_out: true, offset: 20 });
    expect(screen.queryByRole('article', { name: 'resolved.flac' })).not.toBeInTheDocument();

    await user.click(screen.getByRole('radio', { name: 'Weak' }));
    expect(await screen.findByRole('article', { name: 'weak.flac' })).toBeInTheDocument();
    expect(duplicateRequests.at(-1)).toMatchObject({ match_level: 'weak', timed_out: true, offset: 0 });
    expect(screen.getByRole('checkbox', { name: timeoutReason })).toBeChecked();
    expect(screen.queryByRole('article', { name: 'timed-0.flac' })).not.toBeInTheDocument();
  });

  it('heads each group with the title of its recommended copy and keeps the exact path next to it', async () => {
    const titled = threeCopies();
    titled.files[0] = { ...titled.files[0]!, media: { has_cover: false, title: 'Midnight Train' } };
    const untitled = makeGroup(['Music/Other/take-two.flac', 'Music/Other/take-two (1).flac'], [['Music/Other/take-two.flac', 'Music/Other/take-two (1).flac', 'identical_file']], {
      id: 'group-2',
    });
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [titled, untitled] },
    });

    const first = within(await screen.findByRole('article', { name: 'Midnight Train' }));
    expect(first.getByText('3 copies')).toBeInTheDocument();
    expect(first.getByText(original, { selector: 'p' })).toBeInTheDocument();
    const second = within(screen.getByRole('article', { name: 'take-two.flac' }));
    expect(second.getByText('2 copies')).toBeInTheDocument();
    expect(second.getByText('Music/Other/take-two.flac', { selector: 'p' })).toBeInTheDocument();
  });

  it('omits the match-level selector for a strict-only scan', async () => {
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(false)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [makeGroup([original, twin], [[original, twin, 'identical_pcm']])] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    expect(screen.queryByRole('radio', { name: 'Weak' })).not.toBeInTheDocument();
    expect(card.getByText('Copy 1 · Strict · Identical decoded audio')).toBeInTheDocument();
  });

  it('blocks a deletion that would leave a copy without a surviving direct match', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies()] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    await user.click(card.getByRole('checkbox', { name: 'Delete copy 1' }));
    expect(card.getByRole('button', { name: 'Delete 3 selected copies…' })).toBeDisabled();
    expect(card.getByText('Each copy to delete needs a directly matching copy that stays. Check copy 1, 2, 3.')).toBeInTheDocument();

    await user.click(card.getByRole('checkbox', { name: 'Delete copy 2' }));
    expect(card.getByRole('button', { name: 'Delete 2 selected copies…' })).toBeDisabled();
    expect(card.getByText('Each copy to delete needs a directly matching copy that stays. Check copy 3.')).toBeInTheDocument();

    await user.click(card.getByRole('checkbox', { name: 'Delete copy 3' }));
    expect(card.getByRole('button', { name: 'Delete 1 selected copy…' })).toBeEnabled();
  });

  it('previews the exact files and deletes only after the confirmation', async () => {
    const user = userEvent.setup();
    const lyrics = ['Music/Copy/01 Song.lrc', 'Music/Copy/01 Song.zh.lrc', 'Music/Copy/01 Song.en.vtt'];
    const { previews, deletions } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies({}, 'similar_audio')] },
      lyricsOf: { [twin]: lyrics },
      affectedLinks: ['Playlist/01 Song.lrc'],
    });

    const weak = await screen.findByRole('checkbox', { name: 'Delete copy 3' });
    expect(weak).not.toBeChecked();
    await user.click(weak);
    await user.click(screen.getByRole('button', { name: 'Delete 2 selected copies…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete copies permanently' });
    expect(previews).toEqual([{ groupId: 'group-1', paths: [twin, lossy] }]);
    expect(deletions).toEqual([]);
    expect(await within(dialog).findByRole('list', { name: 'Audio files' })).toHaveTextContent(twin);
    const lyricsList = within(dialog).getByRole('list', { name: 'Lyrics and subtitle files' });
    expect(lyricsList).toHaveAttribute('tabindex', '0');
    expect(within(lyricsList).getAllByRole('listitem').map((entry) => entry.textContent)).toEqual(lyrics);
    expect(within(dialog).getByRole('list', { name: 'Managed symlinks to be removed' })).toHaveTextContent('Playlist/01 Song.lrc');
    expect(within(dialog).getByText(appI18n.t('duplicates.delete.summary', { audio: 2, lyrics: 3 }))).toBeInTheDocument();
    await waitFor(() => {
      expect(within(dialog).getByText(appI18n.t('musicArchive.affectedLinkCount', { count: 1 }))).toBeVisible();
      expect(within(dialog).getByText(appI18n.t('duplicates.delete.permanent'))).toBeVisible();
    });

    const confirm = within(dialog).getByRole('button', { name: 'Delete 5 files permanently' });
    expect(confirm.style.getPropertyValue('--button-bg')).toBe('var(--mantine-color-red-9)');
    await user.click(confirm);
    await waitFor(() => expect(deletions).toEqual([{ groupId: 'group-1', paths: [twin, lossy], token: 'token-1' }]));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    const card = within(screen.getByRole('article', { name: '01 Song.flac' }));
    expect(card.getByText('Resolved')).toBeInTheDocument();
    expect(card.getByText('2 copies deleted')).toBeInTheDocument();
    expect(card.getAllByText('Deleted')).toHaveLength(2);
    expect(card.queryByRole('button', { name: /Delete \d+ selected/ })).not.toBeInTheDocument();
    expect(card.getByText('The chosen copies were deleted.')).toBeInTheDocument();
  });

  it('marks deleted files in the scanned-files list after the copies are deleted', async () => {
    const user = userEvent.setup();
    const scanned = [original, twin, lossy].map((path, index) =>
      makeItem(index + 1, { status: 'unchanged', reason: null, missing: [], path, actual_path: path }),
    );
    renderApp('/jobs/job-1', {
      jobs: [{ ...duplicateJob(true), unchanged: 3 }],
      items: { 'job-1': scanned },
      duplicates: { 'job-1': [threeCopies()] },
    });

    await user.click(await screen.findByRole('button', { name: 'Delete 2 selected copies…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete copies permanently' });
    await waitFor(() => expect(within(dialog).getByText(appI18n.t('musicArchive.affectedLinkCount', { count: 0 }))).toBeVisible());
    await user.click(await within(dialog).findByRole('button', { name: 'Delete 2 files permanently' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());

    const files = await showFiles(user);
    expect(await files.findAllByText('Deleted as a duplicate')).toHaveLength(2);
  });

  it('refreshes the job when a background deletion reports new deleted files', async () => {
    const user = userEvent.setup();
    const scanned = [original, twin, lossy].map((path, index) =>
      makeItem(index + 1, { status: 'unchanged', reason: null, missing: [], path, actual_path: path }),
    );
    const state = {
      jobs: [{ ...duplicateJob(true), unchanged: 3 }],
      items: { 'job-1': scanned },
      duplicates: { 'job-1': [threeCopies({ state: 'deleting' })] },
    };
    renderApp('/jobs/job-1', state);

    expect(await screen.findByRole('article', { name: '01 Song.flac' })).toBeInTheDocument();
    state.duplicates = { 'job-1': [threeCopies({ state: 'resolved', deleted: [twin, lossy] })] };
    state.jobs = [{ ...duplicateJob(true), unchanged: 1, updated: 2 }];
    state.items = {
      'job-1': scanned.map((item) =>
        item.path === original ? item : { ...item, status: 'updated', actual_path: '', reason: 'duplicate_deleted' },
      ),
    };

    expect(await screen.findByText('Resolved', { selector: 'span' }, { timeout: 8_000 })).toBeInTheDocument();
    const files = await showFiles(user);
    expect(await files.findAllByText('Deleted as a duplicate')).toHaveLength(2);
  }, 15_000);

  it('refreshes the job after a failed deletion request, because the server may already have started', async () => {
    const user = userEvent.setup();
    const { reasonCountRequests } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies()] },
      deleteFailure: new ApiError(500, 'internal_error', 'failed'),
    });

    await user.click(await screen.findByRole('button', { name: 'Delete 2 selected copies…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete copies permanently' });
    const requestsBefore = reasonCountRequests.length;
    await user.click(await within(dialog).findByRole('button', { name: 'Delete 2 files permanently' }));
    expect(await within(dialog).findByText(/The files could not be deleted/)).toBeInTheDocument();
    await waitFor(() => expect(reasonCountRequests.length).toBeGreaterThan(requestsBefore));
  });

  it('asks for a new review when the files changed after the preview', async () => {
    const user = userEvent.setup();
    const { previews, deletions } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies()] },
      deleteFailure: new ApiError(409, 'duplicate_conflict', 'conflict'),
    });

    await user.click(await screen.findByRole('button', { name: 'Delete 2 selected copies…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete copies permanently' });
    await user.click(await within(dialog).findByRole('button', { name: 'Delete 2 files permanently' }));
    expect(await within(dialog).findByText('The files changed after this preview. Review the deletion again.')).toBeInTheDocument();
    expect(within(dialog).getByRole('button', { name: 'Delete 2 files permanently' })).toBeDisabled();

    await user.click(within(dialog).getByRole('button', { name: 'Review again' }));
    await waitFor(() => expect(previews).toHaveLength(2));
    await waitFor(() => expect(within(dialog).getByRole('button', { name: 'Delete 2 files permanently' })).toBeEnabled());
    await user.click(within(dialog).getByRole('button', { name: 'Delete 2 files permanently' }));
    await waitFor(() => expect(deletions.map((deletion) => deletion.token)).toEqual(['token-1', 'token-2']));
  });

  it('refreshes an open group after a timeout and removes it from the filter after a successful retry', async () => {
    const user = userEvent.setup();
    const { duplicateRequests, deletions } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)], items: {}, duplicates: { 'job-1': [threeCopies()] },
      deleteFailure: new ApiError(409, 'file_busy_timeout', 'timed out'),
    });
    await user.click(await screen.findByRole('button', { name: 'Delete 2 selected copies…' }));
    const dialog = within(await screen.findByRole('dialog', { name: 'Delete copies permanently' }));
    const before = duplicateRequests.length;
    await user.click(await dialog.findByRole('button', { name: 'Delete 2 files permanently' }));
    expect(await dialog.findByRole('alert')).toHaveTextContent(timeoutReason);
    expect(dialog.getByRole('button', { name: 'Review again' })).toBeEnabled();
    expect(dialog.getByRole('button', { name: 'Delete 2 files permanently' })).toBeDisabled();
    await waitFor(() => expect(duplicateRequests.length).toBeGreaterThan(before));
    await user.click(dialog.getByRole('button', { name: 'Cancel' }));
    expect(await within(group()).findByText(timeoutReason)).toBeInTheDocument();

    await user.click(screen.getByRole('checkbox', { name: timeoutReason }));
    await user.click(await screen.findByRole('button', { name: 'Delete 2 selected copies…' }));
    await user.click(await within(await screen.findByRole('dialog', { name: 'Delete copies permanently' })).findByRole('button', { name: 'Delete 2 files permanently' }));
    await waitFor(() => expect(screen.queryByRole('article', { name: '01 Song.flac' })).not.toBeInTheDocument());
    expect(deletions.map(({ token }) => token)).toEqual(['token-1', 'token-2']);
  });

  it('reports a cancelled queue operation and asks for a fresh deletion review', async () => {
    const user = userEvent.setup();
    const { previews } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies()] },
      deleteFailure: new ApiError(409, 'duplicate_cancelled', 'cancelled'),
    });

    await user.click(await screen.findByRole('button', { name: 'Delete 2 selected copies…' }));
    const dialog = within(await screen.findByRole('dialog', { name: 'Delete copies permanently' }));
    await user.click(await dialog.findByRole('button', { name: 'Delete 2 files permanently' }));
    expect(await dialog.findByRole('alert')).toHaveTextContent('The queued deletion was cancelled.');
    expect(dialog.getByRole('button', { name: 'Delete 2 files permanently' })).toBeDisabled();
    await user.click(dialog.getByRole('button', { name: 'Review again' }));
    await waitFor(() => expect(previews).toHaveLength(2));
  });

  it('closes the dialog and the group when a file changed during deletion, because a new scan is needed', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies()] },
      deleteFailure: new ApiError(409, 'duplicate_conflict', 'conflict'),
      conflictOnDeleteFailure: true,
    });

    await user.click(await screen.findByRole('button', { name: 'Delete 2 selected copies…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete copies permanently' });
    await user.click(await within(dialog).findByRole('button', { name: 'Delete 2 files permanently' }));

    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    const card = within(group());
    expect(card.getByRole('alert')).toHaveTextContent('The files changed during deletion, so this group is closed. Run a new scan to review it again.');
    expect(card.getByText('Files changed', { selector: 'span' })).toBeInTheDocument();
    expect(card.queryByRole('button', { name: /Delete \d+ selected/ })).not.toBeInTheDocument();
    expect(card.queryByRole('button', { name: 'Keep all copies' })).not.toBeInTheDocument();
    expect(card.getByRole('checkbox', { name: 'Delete copy 2' })).toBeDisabled();
  });

  it('offers no action on a group that is already closed by a conflict', async () => {
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies({ state: 'conflict' })] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    expect(card.getByRole('alert')).toHaveTextContent('Run a new scan to review it again.');
    expect(card.queryByRole('button', { name: /Delete \d+ selected/ })).not.toBeInTheDocument();
    expect(card.queryByRole('button', { name: 'Keep all copies' })).not.toBeInTheDocument();
    expect(card.getAllByRole('checkbox').every((box) => (box as HTMLInputElement).disabled)).toBe(true);
  });

  it('shows the recorded cause under a group that stopped on a conflict or is still pending', async () => {
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies({ state: 'conflict', diagnostic: { stage: 'delete', message: 'unlink Music/02 Song.flac: Permission denied (os error 13)' } })] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    expect(card.getByText('Deleting')).toBeInTheDocument();
    expect(card.getByText('unlink Music/02 Song.flac: Permission denied (os error 13)')).toBeInTheDocument();
  });

  it('keeps all copies of a group without deleting anything', async () => {
    const user = userEvent.setup();
    const { kept, deletions } = renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies()] },
    });

    await user.click(await screen.findByRole('button', { name: 'Keep all copies' }));
    expect(await within(group()).findByText('All copies were kept.')).toBeInTheDocument();
    expect(kept).toEqual(['group-1']);
    expect(deletions).toEqual([]);
    expect(within(group()).getByText('Kept')).toBeInTheDocument();
  });

  it('shows the stored state of a group whose deletion is under way and keeps its copies from being chosen', async () => {
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(false)],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [makeGroup([original, twin], [[original, twin, 'identical_file']], { state: 'deleting', deleted: [twin] })] },
    });

    const card = within(await screen.findByRole('article', { name: '01 Song.flac' }));
    expect(card.getByText('Pending verification', { selector: 'span' })).toBeInTheDocument();
    expect(card.getByText('1 copy deleted')).toBeInTheDocument();
    expect(card.getByRole('checkbox', { name: 'Delete copy 2' })).toBeDisabled();
    expect(card.queryByRole('button', { name: 'Keep all copies' })).not.toBeInTheDocument();
  });

  it('distinguishes zero groups from a filtered list and reports the total in the queue', async () => {
    const { duplicateRequests } = renderApp('/jobs/job-1', {
      jobs: [{ ...duplicateJob(false), duplicate_group_count: 0 }], items: {}, duplicates: { 'job-1': [] },
    });
    expect(await screen.findByText(/Files read: 3 · Strict · Duplicate groups: 0/)).toBeVisible();
    const queue = within(screen.getByRole('region', { name: 'Job queue' }));
    expect(await queue.findByText(/Files read: 3 · Duplicate groups: 0/)).toBeVisible();
    expect(screen.queryByText('No duplicates found for this filter.')).toBeNull();
    expect(screen.queryByRole('checkbox', { name: timeoutReason })).toBeNull();
    expect(duplicateRequests).toHaveLength(1);
  });

  it('waits for the scan to finish before it asks for results', async () => {
    const { duplicateRequests } = renderApp('/jobs/job-1', {
      jobs: [{ ...duplicateJob(false), state: 'running', result: null }],
      items: { 'job-1': [] },
      duplicates: { 'job-1': [threeCopies()] },
    });

    expect(await screen.findByText('Results appear when the scan finishes.')).toBeInTheDocument();
    expect(duplicateRequests).toEqual([]);
  });

  it.each([
    ['cancelled', { state: 'cancelled', can_resume: true, recovery: 'restart', result: null }],
    ['interrupted', { state: 'finished', result: 'failed', reason: 'recovery_unavailable' }],
  ] as const)('reports an incomplete %s scan without a running message', async (label, outcome) => {
    const { duplicateRequests } = renderApp('/jobs/job-1', {
      jobs: [{ ...duplicateJob(false), ...outcome }],
      items: {},
    });
    const message = label === 'cancelled' ? /Files read: 3 · No groups generated yet · Scans from the beginning/ : /The scan ended before completion/;
    const main = within(screen.getByRole('main'));
    expect(await main.findByText(message)).toBeVisible();
    if (label === 'cancelled') expect(main.getByRole('button', { name: 'Restart scan' })).toBeEnabled();
    expect(screen.queryByText('Results appear when the scan finishes.')).not.toBeInTheDocument();
    expect(duplicateRequests).toEqual([]);
  });

  it('reports the recorded number of files that fell back to strict matching', async () => {
    renderApp('/jobs/job-1', {
      jobs: [duplicateJob(true)],
      items: {},
      reasonCounts: { 'job-1': { fingerprint_unavailable_for_file: 1234 } },
      duplicates: { 'job-1': [threeCopies()] },
    });
    expect(await screen.findByText(/fingerprints were unavailable · 1,234/)).toBeVisible();
    expect(screen.getByText(/Strict matches have identical file contents or decoded audio/)).toBeVisible();
  });
});

describe('starting a duplicate scan', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('defaults to strict matching and remembers the weak matching choice after submission', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {} });

    await runFromMenu(user, 'Find duplicates');
    await user.click(screen.getByRole('button', { name: 'Start duplicate scan' }));
    await waitFor(() => expect(created).toMatchObject([
      { kind: 'find_duplicates', directory: '', duplicates: { include_weak: false }, remember_configuration: true },
    ]));
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());

    await runFromMenu(user, 'Find duplicates');
    await user.click(screen.getByRole('checkbox', { name: /Include weak matches/ }));
    await user.click(screen.getByRole('button', { name: 'Start duplicate scan' }));
    await waitFor(() => expect(created.at(-1)).toMatchObject({
      kind: 'find_duplicates', directory: '', duplicates: { include_weak: true }, remember_configuration: true,
    }));
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());
    await runFromMenu(user, 'Find duplicates');
    expect(await screen.findByRole('checkbox', { name: /Include weak matches/ })).toBeChecked();
  });

  it('reports that similar-audio matching is unavailable', async () => {
    const user = userEvent.setup();
    renderApp('/', {
      jobs: [],
      items: {},
      createFailure: new ApiError(400, 'fingerprint_unavailable', 'unavailable'),
    });

    await runFromMenu(user, 'Find duplicates');
    await user.click(screen.getByRole('checkbox', { name: /Include weak matches/ }));
    await user.click(screen.getByRole('button', { name: 'Start duplicate scan' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Similar-audio matching is not available on this server. Run a strict scan instead.');
  });

  it('scans the files selected in a finished job', async () => {
    const user = userEvent.setup();
    const items = Array.from({ length: 3 }, (_, index) =>
      makeItem(index + 1, { status: 'unchanged', reason: null, missing: [], path: `Music/Album/0${index + 1}.flac`, actual_path: `Music/Album/0${index + 1}.flac` }),
    );
    const { created } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'scan', directory: 'Music', unchanged: 3 })],
      items: { 'job-1': items },
    });

    await user.click(await screen.findByRole('button', { name: /^All results/ }));
    const all = await screen.findByRole('checkbox', { name: 'Select all matching files' });
    await waitFor(() => expect(all).toBeEnabled());
    await user.click(all);
    const bar = await screen.findByRole('region', { name: 'Actions for selected files' });
    const action = within(bar).queryByRole('button', { name: 'Find duplicates' });
    await user.click(action ?? within(bar).getByRole('button', { name: 'More' }));
    if (action === null) await user.click(await screen.findByRole('menuitem', { name: 'Find duplicates', hidden: true }));
    const inspector = await screen.findByRole('complementary', { name: 'Inspector' });
    expect(within(inspector).getAllByText('3 selected files').length).toBeGreaterThan(0);
    await user.click(within(inspector).getByRole('checkbox', { name: /Include weak matches/ }));
    await user.click(within(inspector).getByRole('button', { name: 'Start duplicate scan' }));
    await waitFor(() =>
      expect(created).toMatchObject([
        {
          kind: 'find_duplicates',
          directory: '',
          duplicates: { include_weak: true },
          remember_configuration: true,
          selection: { mode: 'files', ids: expect.any(Array) },
        },
      ]),
    );
    expect((created[0] as { selection: { ids: string[] } }).selection.ids).toHaveLength(3);
  });
});
