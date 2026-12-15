import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { expect, it } from 'vitest';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob } from '../../test/fakeApi';
import { JobSettings } from '../jobs/JobSettings';
import { filterReasonsFor } from '../jobs/labels';
import { RunZone } from '../files/FileRow';
import { ActionPanel } from '../shell/ActionPanel';
import type { ActionTarget } from '../shell/inspectorRequest';
import { musicArchive as copy } from './en';
import { defaultMusicArchiveForm, toMusicArchiveOptions } from './options';

function setup(target: ActionTarget = { kind: 'folder', directory: 'Inbox' }) {
  const fake = createFakeApi({
    jobs: [], items: {},
    archivePreferences: { album_directory_template: 'Music/{album}', match_mode: 'relaxed' },
    taggingPreference: ['discogs', 'musicbrainz'],
    refinement: { catalogs: ['musicbrainz', 'discogs'] },
  });
  render(
    <Providers api={fake.api}>
      <ActionPanel action="archive_music" target={target} onCreated={() => {}} onCancel={() => {}} />
    </Providers>,
  );
  return { user: userEvent.setup(), created: fake.created };
}

it('keeps both examples and the automatic attachment risk visible with collapsed settings', async () => {
  const { user, created } = setup();
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  const tracks = within(screen.getByRole('group', { name: copy.tracks }));
  expect(albums.getByText('/Mira Lane/Night Train/CD2/take03.flac')).toBeVisible();
  expect(tracks.getByText('/Mira Lane/take03.flac')).toBeVisible();
  expect(screen.getAllByRole('note')).toHaveLength(1);
  expect(albums.getByText(copy.targetPeers)).toBeVisible();
  expect(screen.getByRole('note')).toHaveTextContent(appI18n.t('automaticDecision.attachments'));
  await user.click(albums.getByRole('switch'));
  expect(screen.queryByText(copy.targetPeers)).toBeNull();
  expect(screen.queryByRole('note')).toBeNull();
  await user.selectOptions(tracks.getByRole('combobox', { name: copy.trackRange }), 'all');
  await user.click(tracks.getByRole('switch'));
  expect(screen.getByRole('alert')).toHaveTextContent(copy.disabled);
  const submit = screen.getByRole('button', { name: copy.submit });
  expect(submit).toBeDisabled();
  await user.click(tracks.getByRole('switch'));
  await user.click(submit);
  await waitFor(() => expect(created).toHaveLength(1));
  expect(created[0]).toEqual({
    kind: 'archive_music', directory: 'Inbox',
    archive_music: { albums: null, tracks: { destination: '', directory_template: '{artist}', filename_template: null, include_album_tracks: true }, update_cue: true },
  });
});

it('opens the normal form for a frozen selection and submits only effective remembered settings', async () => {
  const { user, created } = setup({ kind: 'files', scope: { ids: ['x', 'y'], unavailable: 1, hidden: 1 } });
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  expect(screen.getByText(copy.selectedScope)).toBeVisible();
  expect(screen.queryByText(copy.targetPeers)).toBeNull();
  expect(screen.queryByText(copy.folderScope)).toBeNull();
  await user.click(albums.getByRole('button', { name: copy.edit }));
  const layout = albums.getByRole('combobox', { name: copy.folder });
  await user.selectOptions(layout, 'custom');
  expect(albums.getByRole('textbox', { name: appI18n.t('archive.folderTemplate') })).toHaveValue('Music/{album}');
  expect(albums.queryByRole('button', { name: copy.online })).toBeNull();
  await user.selectOptions(layout, 'keep');
  expect(albums.queryByRole('radio', { name: copy.outputMove })).not.toBeInTheDocument();
  expect(albums.getByText(copy.inPlaceOutput)).toBeVisible();
  expect(albums.queryByRole('button', { name: copy.advanced })).toBeNull();
  expect(albums.queryByRole('combobox', { name: copy.disc })).toBeNull();
  await user.selectOptions(albums.getByRole('combobox', { name: copy.name }), '{track} - {title}');
  await user.click(screen.getByRole('button', { name: copy.submit }));
  await waitFor(() => expect(created).toHaveLength(1));
  expect(created[0]).toMatchObject({
    kind: 'archive_music', directory: '', selection: { mode: 'files', ids: ['x', 'y'] },
    archive_music: { albums: { destination: null, filename_template: '{track} - {title}' } },
  });
  expect(created[0]).not.toHaveProperty('remember_album_directory_template');
  expect(created[0]).not.toHaveProperty('remember_sources');
});

it('uses independent output and conflict settings above the fold and activates submission explicitly', async () => {
  const { user, created } = setup();
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  const tracks = within(screen.getByRole('group', { name: copy.tracks }));
  expect(albums.getByRole('button', { name: copy.edit })).toHaveAttribute('aria-expanded', 'false');
  expect(albums.getByRole('radio', { name: copy.outputMove })).toBeChecked();
  await user.click(albums.getByText(copy.outputCopy, { exact: true }));
  expect(albums.getByRole('radio', { name: copy.outputCopy })).toBeChecked();
  expect(albums.getByText(copy.copyRisk)).toBeVisible();
  expect(albums.queryByText(copy.linkRisk)).not.toBeInTheDocument();
  expect(albums.queryByText(copy.targetPeers)).not.toBeInTheDocument();
  expect(albums.queryByRole('note')).not.toBeInTheDocument();
  expect(tracks.getByRole('radio', { name: copy.outputMove })).toBeChecked();
  expect(tracks.getByText(`${copy.outputConflict} · ${copy.conflictKeepBoth}`)).toBeVisible();
  await user.click(albums.getByRole('button', { name: copy.advanced }));
  const releases = albums.getByRole('combobox', { name: appI18n.t('groupAlbums.releaseMode') });
  expect(releases).toHaveValue('copy');
  expect(within(releases).queryByRole('option', { name: copy.releaseLink })).not.toBeInTheDocument();
  expect(albums.getByRole('checkbox', { name: copy.merge })).toBeChecked();
  expect(albums.queryByText(appI18n.t('fileOrganization.attachmentPolicy'))).not.toBeInTheDocument();
  await user.selectOptions(releases, 'first');
  await user.click(albums.getByText(copy.outputLink, { exact: true }));
  expect(releases).toHaveValue('first');
  expect(albums.queryByRole('checkbox', { name: appI18n.t('groupAlbums.additionalEnable') })).not.toBeInTheDocument();
  await user.selectOptions(releases, 'link');
  expect(albums.getByRole('checkbox', { name: appI18n.t('groupAlbums.additionalEnable') })).toBeVisible();
  expect(albums.getByText(copy.linkRisk)).toBeVisible();
  await user.click(albums.getByText(copy.outputCopy, { exact: true }));
  expect(releases).toHaveValue('copy');
  const conflict = albums.getByRole('combobox', { name: copy.outputConflict });
  expect(conflict).toHaveValue('skip');
  await user.selectOptions(conflict, 'keep_both');
  conflict.focus();
  await user.keyboard('{Enter}');
  expect(created).toHaveLength(0);
  screen.getByRole('button', { name: copy.submit }).focus();
  await user.keyboard('{Enter}');
  await waitFor(() => expect(created).toMatchObject([{
    archive_music: {
      albums: { output: 'copy', conflict: 'keep_both', release_mode: 'copy', attachment_policy: 'keep_all' },
      tracks: { destination: '' },
    },
  }]));
});

it('limits destination peer changes to merging in a destination and requires explicit activation to submit', async () => {
  const { user, created } = setup();
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  albums.getByRole('switch').focus();
  await user.keyboard('{Enter}');
  await user.click(albums.getByRole('button', { name: copy.advanced }));
  const merge = albums.getByRole('checkbox', { name: copy.merge });
  await user.click(merge);
  expect(albums.queryByText(copy.targetPeers)).toBeNull();
  await user.click(merge);
  expect(albums.getByText(copy.targetPeers)).toBeVisible();
  await user.click(albums.getByRole('button', { name: copy.edit }));
  await user.selectOptions(albums.getByRole('combobox', { name: copy.folder }), 'keep');
  expect(albums.queryByText(copy.targetPeers)).toBeNull();
  await user.selectOptions(albums.getByRole('combobox', { name: copy.name }), 'custom');
  await user.click(albums.getByRole('textbox', { name: appI18n.t('archive.filenameTemplate') }));
  await user.keyboard('{Enter}');
  expect(created).toHaveLength(0);
  screen.getByRole('button', { name: copy.submit }).focus();
  await user.keyboard('{Enter}');
  await waitFor(() => expect(created).toHaveLength(1));
});

it('shows the album match mode and source order from the submitted run in history', () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  const job = makeJob({ kind: 'archive_music', archive_music: {
    albums: { destination: 'Shelf', prefer_cache: false, match_mode: 'relaxed', catalogs: ['discogs', 'musicbrainz'] },
    tracks: null,
  } });
  render(<Providers api={api}><JobSettings job={job} /></Providers>);
  expect(screen.getByText(/Discogs → MusicBrainz/)).toBeVisible();
  expect(screen.getByText(appI18n.t('tagging.matchModes.relaxed'))).toBeVisible();
  expect(screen.getByText(appI18n.t('sourceCache.bypassed'))).toBeVisible();
});

it('shows the recorded output settings and their consequences for each rule in history', () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  const form = defaultMusicArchiveForm();
  Object.assign(form.albums, { destination: 'Album shelf', output: 'copy', conflict: 'keep_both' });
  Object.assign(form.tracks, { destination: 'Loose shelf', output: 'link' });
  const job = makeJob({ kind: 'archive_music', archive_music: toMusicArchiveOptions(form) });
  render(<Providers api={api}><JobSettings job={job} /></Providers>);
  const album = within(screen.getByText(copy.albums, { selector: 'dt' }).parentElement!);
  const tracks = within(screen.getByText(copy.tracks, { selector: 'dt' }).parentElement!);
  expect(album.getByText(copy.outputCopy, { exact: true })).toBeVisible();
  expect(album.getByText('/Album shelf', { exact: true })).toBeVisible();
  expect(album.getByText(`${copy.outputConflict} · ${copy.conflictKeepBoth}`)).toBeVisible();
  expect(album.getByText(copy.copyRisk)).toBeVisible();
  expect(tracks.getByText(copy.outputLink, { exact: true })).toBeVisible();
  expect(tracks.getByText('/Loose shelf', { exact: true })).toBeVisible();
  expect(tracks.getByText(`${copy.outputConflict} · ${copy.conflictSkip}`)).toBeVisible();
  expect(tracks.getByText(copy.linkRisk)).toBeVisible();
});

it('shows the preserved name reason and the exact missing tags even on an unchanged result', () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  expect(filterReasonsFor('archive_music')).toEqual(expect.arrayContaining([
    'non_album_track_excluded', 'album_assignment_ambiguous', 'album_dependency_cycle', 'filename_preserved',
  ]));
  render(
    <Providers api={api}>
      <RunZone kind="archive_music" result={{
        path: 'Music/take03.flac', actual_path: 'Music/take03.flac', outcome: 'unchanged', status: 'unchanged',
        reason: 'filename_preserved', missing: ['title'], links: [], updated_fields: [],
      }} />
    </Providers>,
  );
  expect(screen.getByText(copy.keptName)).toBeVisible();
  expect(screen.getByText(appI18n.t('files.missingField', { field: appI18n.t('tagFields.title') }))).toBeVisible();
});
