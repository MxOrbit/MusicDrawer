import { act, render, renderHook, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { expect, it, vi } from 'vitest';
import type { ArchivePreferences, MusicArchiveOptions } from '../../api/types';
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
import { useMusicArchiveForm } from './useMusicArchiveForm';

function setup(target: ActionTarget = { kind: 'folder', directory: 'Inbox' }) {
  const fake = createFakeApi({
    jobs: [], items: {},
    directories: { '': ['Inbox', 'Fav', 'Outer'] },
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
  expect(screen.getByRole('note')).toHaveTextContent(appI18n.t('automaticDecision.attachments'));
  await user.click(albums.getByRole('switch'));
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
    archive_music: { mode: 'scan', include_target_extras: false, albums: null, tracks: { destination: '', directory_template: '{artist}', filename_template: null, include_album_tracks: true }, update_cue: true },
  });
});

it('opens the normal form for a frozen selection and submits only effective remembered settings', async () => {
  const { user, created } = setup({ kind: 'files', scope: { ids: ['x', 'y'], unavailable: 1, hidden: 1 } });
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  expect(screen.getByText(copy.selectedScope)).toBeVisible();
  expect(screen.queryByText(copy.folderScope)).toBeNull();
  expect(screen.queryByText(copy.scopeLabel)).not.toBeInTheDocument();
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
  expect(created[0]).not.toHaveProperty('archive_music.mode');
  expect(created[0]).not.toHaveProperty('archive_music.include_target_extras');
  expect(created[0]).not.toHaveProperty('remember_album_directory_template');
  expect(created[0]).not.toHaveProperty('remember_sources');
  expect(created[0]).not.toHaveProperty('remember_match_mode');
});

it('keeps the shared source preference but omits the mode preference when metadata forces strict matching', async () => {
  const { user, created } = setup();
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  const remember = { name: appI18n.t('rules.rememberMode') };
  await user.click(albums.getByRole('button', { name: copy.online }));
  expect(albums.getByRole('checkbox', remember)).toBeChecked();
  expect(albums.getByRole('radio', { name: appI18n.t('tagging.matchModes.relaxed') })).toBeChecked();
  await user.click(albums.getByRole('radio', { name: copy.selection.strategy.merge }));
  await user.click(albums.getByRole('checkbox', { name: copy.selection.unify }));
  await user.click(albums.getByRole('radio', { name: copy.selection.preference.online }));
  expect(albums.queryByRole('checkbox', remember)).not.toBeInTheDocument();
  await user.click(screen.getByRole('button', { name: copy.submit }));
  await waitFor(() => expect(created[0]).toMatchObject({
    remember_sources: true, archive_music: { albums: { match_mode: 'strict' } },
  }));
  expect(created[0]).not.toHaveProperty('remember_match_mode');
});

it('loads archive options independently of pending preferences and preserves only the current execution mode', async () => {
  const saved: ArchivePreferences = {
    album_directory_template: 'Saved/{album}', album_filename_template: null,
    track_directory_template: null, track_filename_template: null, match_mode: 'relaxed',
  };
  let respond!: (preferences: ArchivePreferences) => void;
  const delayed = new Promise<ArchivePreferences>((resolve) => { respond = resolve; });
  const { api } = createFakeApi({ jobs: [], items: {}, taggingPreference: ['musicbrainz'] });
  vi.spyOn(api, 'getArchivePreferences').mockReturnValueOnce(delayed).mockResolvedValue(saved);
  const { result } = renderHook(() => useMusicArchiveForm(true, 'Inbox'), {
    wrapper: ({ children }) => <Providers api={api}>{children}</Providers>,
  });
  expect(result.current.pending).toBe(true);
  act(() => result.current.setForm({ ...result.current.form, includeTargetExtras: true }));
  const options: MusicArchiveOptions = {
    mode: 'full', include_target_extras: true,
    albums: {
      destination: 'Shelf', directory_template: 'Copied/{album_artist}/{album}', custom_directory: true,
      catalogs: ['discogs'], match_mode: 'strict',
    },
    tracks: null,
  };
  act(() => result.current.load(options));
  await act(async () => respond(saved));
  await waitFor(() => expect(result.current.ready).toBe(true));
  expect(result.current.valid).toBe(false);
  expect(result.current.options).toMatchObject({
    mode: 'scan', include_target_extras: false, albums: options.albums, tracks: null,
  });
  expect(Object.values(result.current.remember).every((control) => !control.checked)).toBe(true);
  expect(result.current.rememberRequest).toEqual({});
  act(() => result.current.remember.album_directory_template.onChange(true));
  expect(result.current.rememberRequest).toEqual({ remember_album_directory_template: true });

  act(() => result.current.load(undefined));
  await waitFor(() => expect(result.current.ready).toBe(true));
  expect(result.current.valid).toBe(true);
  expect(result.current.form.albums).toMatchObject({ customFolder: 'Saved/{album}', catalogs: ['musicbrainz'], matchMode: 'relaxed' });
  expect(result.current.rememberRequest).toEqual({ remember_sources: true, remember_match_mode: true });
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

it('requires explicit activation to submit when editing in-place templates', async () => {
  const { user, created } = setup();
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  albums.getByRole('switch').focus();
  await user.keyboard('{Enter}');
  await user.click(albums.getByRole('button', { name: copy.edit }));
  await user.selectOptions(albums.getByRole('combobox', { name: copy.folder }), 'keep');
  await user.selectOptions(albums.getByRole('combobox', { name: copy.name }), 'custom');
  await user.click(albums.getByRole('textbox', { name: appI18n.t('archive.filenameTemplate') }));
  await user.keyboard('{Enter}');
  expect(created).toHaveLength(0);
  screen.getByRole('button', { name: copy.submit }).focus();
  await user.keyboard('{Enter}');
  await waitFor(() => expect(created).toHaveLength(1));
});

it('uses one keyboard-accessible scope before both rules and omits the hidden opt-in', async () => {
  const { user, created } = setup();
  const scope = await screen.findByRole('radiogroup', { name: copy.scopeLabel });
  expect(screen.getAllByRole('radiogroup', { name: copy.scopeLabel })).toHaveLength(1);
  expect(scope.compareDocumentPosition(screen.getByRole('group', { name: copy.albums })))
    .toBe(Node.DOCUMENT_POSITION_FOLLOWING);
  const scan = within(scope).getByRole('radio', { name: copy.scopeMode.scan });
  const extra = () => screen.queryByRole('checkbox', { name: copy.scopeExtras });
  expect(scan).toBeChecked();
  expect(scope).toHaveAccessibleDescription(expect.stringContaining(appI18n.t('directoryPicker.root')));
  expect(extra()).not.toBeChecked();
  scan.focus();
  await user.tab();
  expect(extra()).toHaveFocus();
  await user.keyboard(' ');
  expect(extra()).toBeChecked();
  await user.tab({ shift: true });
  await user.keyboard('{ArrowLeft}');
  expect(within(scope).getByRole('radio', { name: copy.scopeMode.database })).toBeChecked();
  expect(extra()).not.toBeInTheDocument();
  expect(scope).toHaveAccessibleDescription(expect.stringContaining(copy.scopeHelp.database));
  await user.keyboard('{ArrowRight}');
  expect(extra()).not.toBeChecked();
  await user.keyboard('{ArrowLeft}');
  await user.click(screen.getByRole('button', { name: copy.submit }));
  await waitFor(() => expect(created).toHaveLength(1));
  expect(created[0]).toMatchObject({ archive_music: { mode: 'database' } });
  expect(created[0]).not.toHaveProperty('archive_music.include_target_extras');
});

it('revokes the opt-in when a destination is hidden, restored or replaced', async () => {
  const { user, created } = setup();
  const albums = within(await screen.findByRole('group', { name: copy.albums }));
  await user.click(albums.getByRole('switch'));
  const tracks = within(screen.getByRole('group', { name: copy.tracks }));
  await user.click(tracks.getByRole('button', { name: copy.edit }));
  const layout = tracks.getByRole('combobox', { name: copy.folder });
  const extras = () => screen.getByRole('checkbox', { name: copy.scopeExtras });
  async function chooseDestination(name: string) {
    await user.click(tracks.getByRole('button', { name: appI18n.t('archive.chooseDestination') }));
    const picker = within(await screen.findByRole('dialog', { name: appI18n.t('archive.pickerTitle') }));
    await user.click(picker.getByRole('button', { name: 'Music root' }));
    await user.click(await picker.findByRole('button', { name: `Open ${name}` }));
    await user.click(await picker.findByRole('button', { name: `Use ${name}` }));
  }
  await chooseDestination('Fav');
  await user.click(extras());
  expect(extras()).toBeChecked();
  await user.selectOptions(layout, 'keep');
  expect(screen.queryByRole('checkbox', { name: copy.scopeExtras })).not.toBeInTheDocument();
  await user.selectOptions(layout, '{artist}');
  expect(extras()).not.toBeChecked();
  await user.click(extras());
  await chooseDestination('Outer');
  expect(extras()).not.toBeChecked();
  await user.click(screen.getByRole('button', { name: copy.submit }));
  await waitFor(() => expect(created).toMatchObject([{
    archive_music: { mode: 'scan', include_target_extras: false, tracks: { destination: 'Outer' } },
  }]));
});

it('revokes the opt-in when the source changes even with the same destination', async () => {
  const { user, created } = setup();
  await user.click(await screen.findByRole('checkbox', { name: copy.scopeExtras }));
  await user.click(screen.getByRole('button', { name: 'Browse…' }));
  const picker = within(await screen.findByRole('dialog', { name: 'Choose a folder' }));
  await user.click(picker.getByRole('button', { name: 'Music root' }));
  await user.click(await picker.findByRole('button', { name: 'Open Outer' }));
  await user.click(await picker.findByRole('button', { name: 'Use Outer' }));
  expect(screen.getByRole('checkbox', { name: copy.scopeExtras })).not.toBeChecked();
  await user.click(screen.getByRole('button', { name: copy.submit }));
  await waitFor(() => expect(created).toMatchObject([{
    directory: 'Outer', archive_music: { mode: 'scan', include_target_extras: false },
  }]));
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

it('shows the effective archive scope for directory runs and hides it for a selection', () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  const job = makeJob({ kind: 'archive_music', directory: 'Inbox', archive_music: {
    mode: 'scan', include_target_extras: true, albums: { destination: 'Inbox/Albums' },
  } });
  const settings = (overrides: Partial<typeof job> = {}) => <Providers api={api}><JobSettings job={{ ...job, ...overrides }} /></Providers>;
  const { rerender } = render(settings());
  expect(screen.getByText(copy.scopeMode.scan, { selector: 'dd' })).toBeVisible();
  expect(screen.getByText(copy.scopeExtras)).toBeVisible();
  rerender(settings({ archive_music: { ...job.archive_music, mode: 'database', include_target_extras: false } }));
  expect(screen.getByText(copy.scopeMode.database, { selector: 'dd' })).toBeVisible();
  expect(screen.queryByText(copy.scopeExtras)).not.toBeInTheDocument();
  rerender(settings({ selected_count: 2 }));
  expect(screen.queryByText(copy.scopeLabel)).not.toBeInTheDocument();
});

it('shows the preserved name reason and the exact missing tags even on an unchanged result', () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  expect(filterReasonsFor('archive_music')).toEqual(expect.arrayContaining([
    'non_album_track_excluded', 'album_assignment_ambiguous', 'album_dependency_cycle', 'filename_preserved',
    'archive_mapping_ambiguous', 'archive_mapping_unverified', 'archive_mapping_different',
    'archive_already_mapped', 'archive_unknown_target',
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
