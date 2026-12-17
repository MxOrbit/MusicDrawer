import { describe, expect, it } from 'vitest';
import {
  archiveDecisionRisks, archiveTargets, defaultMusicArchiveForm, dispositionDirectoryError, effectiveConflict, effectiveReleaseMode,
  isMusicArchiveFormValid, needsCatalogs, preview, toMusicArchiveForm, toMusicArchiveOptions, updateArchiveForm, usesBestAttachment,
} from './options';

describe('music archive rules', () => {
  it('uses distinct active music targets, including nested targets, for the scan opt-in', () => {
    const form = defaultMusicArchiveForm();
    form.includeTargetExtras = true;
    Object.assign(form.albums, { destination: 'Inbox', additional: 'Alias shelf' });
    form.tracks.destination = 'Inbox/Singles';
    const options = () => toMusicArchiveOptions(form, undefined, 'Inbox');
    expect(archiveTargets(form, 'Inbox')).toEqual(['Inbox/Singles']);
    expect(options()).toMatchObject({ mode: 'scan', include_target_extras: true });
    expect(toMusicArchiveOptions(toMusicArchiveForm(options()), undefined, 'Inbox')).toEqual(options());
    form.albums.destination = 'Inbox/Singles';
    expect(archiveTargets(form, 'Inbox')).toEqual(['Inbox/Singles']);
    form.albums.enabled = false;
    form.tracks.layout = 'keep';
    expect(archiveTargets(form, 'Inbox')).toEqual([]);
    expect(options()).not.toHaveProperty('include_target_extras');
  });

  it('defaults to move and preserves the explicit release choice and per-branch output options', () => {
    const form = toMusicArchiveForm({
      albums: { destination: 'Albums', release_mode: 'copy', additional_directory: 'Aliases' },
      tracks: { destination: 'Singles' },
    });
    expect(form.albums.output).toBe('move');
    expect(effectiveConflict(form.albums)).toBe('keep_both');
    expect(effectiveReleaseMode(form.albums)).toBe('copy');
    expect(toMusicArchiveOptions(form).albums).not.toHaveProperty('additional_directory');

    form.albums.output = 'link';
    form.tracks.output = 'copy';
    form.tracks.conflict = 'keep_both';
    const options = toMusicArchiveOptions(form);
    expect(options).toMatchObject({
      albums: { destination: 'Albums', output: 'link', conflict: 'skip', release_mode: 'link', additional_directory: 'Aliases', merge_albums: true, attachment_policy: 'keep_all' },
      tracks: { destination: 'Singles', output: 'copy', conflict: 'keep_both' },
    });
    expect(toMusicArchiveOptions(toMusicArchiveForm(options))).toEqual(options);

    form.albums.releaseMode = 'first';
    const first = toMusicArchiveOptions(form).albums;
    expect(first).toMatchObject({ output: 'link', release_mode: 'first' });
    expect(first).not.toHaveProperty('additional_directory');
    form.albums.layout = 'keep';
    expect(toMusicArchiveOptions(form).albums).toEqual({ destination: null, filename_template: null });
  });

  it('treats saved copy-to-each as the mode default and retains an explicit first release when switching modes', () => {
    const form = toMusicArchiveForm({
      albums: { destination: 'Albums', output: 'copy', release_mode: 'copy' },
      tracks: { destination: 'Singles', output: 'move', conflict: 'keep_both' },
    });
    expect(effectiveReleaseMode(form.albums)).toBe('copy');
    form.albums.output = 'move';
    expect(effectiveReleaseMode(form.albums)).toBe('link');
    form.tracks.output = 'link';
    expect(effectiveConflict(form.tracks)).toBe('skip');
    form.albums.releaseMode = 'first';
    form.albums.output = 'copy';
    expect(toMusicArchiveOptions(form).albums).toMatchObject({ output: 'copy', release_mode: 'first' });
  });
  it('limits tracks to loose files while album routing is active', () => {
    const form = defaultMusicArchiveForm();
    form.tracks.includeAlbumTracks = true;
    expect(toMusicArchiveOptions(form)).toMatchObject({
      albums: { destination: '', merge_albums: true, release_mode: 'link', disc_mode: 'auto', lookup_release_date: false },
      tracks: { destination: '', include_album_tracks: false }, update_cue: true,
    });
    form.albums.enabled = false;
    expect(toMusicArchiveOptions(form)).toMatchObject({ albums: null, tracks: { include_album_tracks: true } });
    form.tracks.enabled = false;
    expect(isMusicArchiveFormValid(form)).toBe(false);
    form.albums.enabled = true;
    expect(isMusicArchiveFormValid(form)).toBe(true);
    expect(toMusicArchiveOptions(form).tracks).toBeNull();
  });

  it('drops hidden options and distinguishes a null destination from the music root', () => {
    const form = defaultMusicArchiveForm();
    Object.assign(form.albums, {
      layout: 'keep', destination: 'Old', additional: 'Links', discMode: 'custom', discTemplate: '',
      customName: '{typo}', catalogs: [], fallbackFolder: '{bad}',
    });
    expect(isMusicArchiveFormValid(form)).toBe(true);
    expect(usesBestAttachment(form)).toBe(false);
    expect(needsCatalogs(form)).toBe(false);
    expect(toMusicArchiveOptions(form).albums).toEqual({ destination: null, filename_template: null });
    expect(toMusicArchiveForm({ albums: {} }).albums.layout).toBe('keep');
    expect(toMusicArchiveForm({ albums: { destination: '' } }).albums.layout).toBe('{album_artist}/{album}');
    form.albums.filename = 'custom';
    expect(isMusicArchiveFormValid(form)).toBe(false);
    form.albums.customName = '{title}';
    expect(preview(form.albums).path).toBe('/Inbox/After Rain.flac');
  });

  it('validates one fallback per active directory template and honors custom presets', () => {
    const form = defaultMusicArchiveForm();
    Object.assign(form.albums, {
      layout: 'custom', customFolder: '{album}', fallbackFolder: '{date}/{album}', discMode: 'custom',
      discTemplate: 'Volume {disc}', fallbackDisc: 'Other', filename: 'custom', customName: '{track} - {title}',
      skipMissingName: true, lookup: true, preferCache: false, releaseMode: 'copy', additional: 'stale', merge: false,
    });
    form.tracks.layout = 'custom';
    form.tracks.customFolder = '{artist}';
    form.tracks.fallbackFolder = 'Singles';
    expect(preview(form.albums).path).toBe('/Night Train/Volume 2/03 - After Rain.flac');
    expect(needsCatalogs(form)).toBe(true);
    expect(usesBestAttachment(form)).toBe(false);
    const options = toMusicArchiveOptions(form);
    expect(options.albums).toMatchObject({
      custom_filename: true, skip_missing_filename: true, fallback_directory: '{date}/{album}', fallback_disc: 'Other',
      merge_albums: false, attachment_policy: 'keep_all', prefer_cache: false,
    });
    expect(options.albums).not.toHaveProperty('additional_directory');
    expect(toMusicArchiveOptions(toMusicArchiveForm(options))).toEqual(options);
    form.albums.fallbackDisc = '{artist}';
    expect(isMusicArchiveFormValid(form)).toBe(false);
    form.albums.discMode = 'auto';
    form.albums.fallbackFolder = null;
    expect(isMusicArchiveFormValid(form)).toBe(true);
    expect(needsCatalogs(form)).toBe(false);
    form.tracks.fallbackFolder = '';
    expect(isMusicArchiveFormValid(form)).toBe(false);
  });

  it('only validates and submits sources when the effective template uses them', () => {
    const form = defaultMusicArchiveForm();
    form.albums.catalogs = ['discogs', 'musicbrainz'];
    form.albums.lookup = true;
    expect(isMusicArchiveFormValid(form, ['musicbrainz'])).toBe(false);
    form.albums.lookup = false;
    expect(isMusicArchiveFormValid(form, ['musicbrainz'])).toBe(true);
    const options = toMusicArchiveOptions(form);
    expect(options.albums).not.toHaveProperty('catalogs');
    expect(options.albums).not.toHaveProperty('match_mode');
    expect(options.albums).not.toHaveProperty('prefer_cache');
  });

  it('shows the loose-track fallback without substituting tags into literal destination names', () => {
    const { tracks } = defaultMusicArchiveForm();
    tracks.layout = 'custom';
    tracks.destination = 'Shelf {album}';
    tracks.customFolder = '{artist}/{album}';
    expect(preview(tracks)).toEqual({ path: '/Inbox/take03.flac', skipped: true });
    tracks.fallbackFolder = 'Loose/{artist}';
    tracks.filename = 'custom';
    tracks.customName = '{album} - {title}';
    expect(preview(tracks).path).toBe('/Shelf {album}/Loose/Mira Lane/take03.flac');
    tracks.skipMissingName = true;
    expect(preview(tracks).skipped).toBe(true);
  });

  it('drops hidden dispositions and album metadata preferences after branch changes', () => {
    const form = toMusicArchiveForm({
      albums: {
        destination: '', directory_template: '{album}', merge_albums: false,
        unit_selection: { strategy: 'merge', disposition: 'delete' },
        unify_album_metadata: true, album_metadata_preference: 'online', lookup_release_date: true, match_mode: 'relaxed',
      },
      tracks: { destination: '', unit_selection: { strategy: 'best', disposition: 'delete' } },
    });
    expect(toMusicArchiveOptions(form).albums).toMatchObject({
      merge_albums: false, unify_album_metadata: true, album_metadata_preference: 'online', lookup_release_date: true,
      match_mode: 'strict', unit_selection: { strategy: 'merge', disposition: 'delete' },
    });
    const offline = updateArchiveForm(form, { ...form, albums: { ...form.albums, lookup: false } });
    expect(offline.albums.albumMetadataPreference).toBe('target');
    expect(toMusicArchiveOptions(offline).albums).not.toHaveProperty('catalogs');
    const changed = updateArchiveForm(form, {
      ...form, albums: { ...form.albums, output: 'link' }, tracks: { ...form.tracks, layout: 'keep' },
    });
    expect(changed.albums.unitSelection).toEqual({ strategy: 'independent', disposition: 'keep', directory: null });
    expect(changed.tracks.unitSelection).toEqual(changed.albums.unitSelection);
    expect(changed.albums.unifyAlbumMetadata).toBe(false);
    expect(changed.albums.albumMetadataPreference).toBe('target');
    expect(archiveDecisionRisks(changed)).toMatchObject({ archiveDelete: false, archiveUnify: false });
    expect(toMusicArchiveOptions(changed).albums).not.toHaveProperty('unify_album_metadata');
    expect(toMusicArchiveOptions(changed).tracks).toEqual({ destination: null, filename_template: null, include_album_tracks: false });
  });

  it('checks the other-copies folder against both rules and the additional output', () => {
    const form = toMusicArchiveForm({
      albums: { destination: 'Out/Albums', additional_directory: 'Extra links' },
      tracks: { destination: 'Out/Tracks', unit_selection: { strategy: 'best', disposition: 'move_to_directory' } },
    });
    const { tracks } = form;
    const error = (folder: string, source = 'Inbox/Sub') => {
      tracks.unitSelection.directory = folder;
      return dispositionDirectoryError(form, tracks, source);
    };
    expect(error('')).toBe('directoryRequired');
    expect(error('Inbox/Sub')).toBe('directorySource');
    expect(error('INBOX')).toBe('directorySource');
    expect(error('Inbox/Sub/Other')).toBeNull();
    expect(error('Inbox/Sub/Other', '')).toBeNull();
    expect(error('Out')).toBe('directoryOutput');
    expect(error('out/TRACKS/Other')).toBe('directoryOutput');
    expect(error('Ｅxtra links/Other')).toBe('directoryOutput');
    expect(error('Out/Tracks-old')).toBeNull();
    form.albums.enabled = false;
    expect(error('Extra links/Other')).toBeNull();
  });
});
