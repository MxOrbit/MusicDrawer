import { describe, expect, it } from 'vitest';
import type { ArchiveAlbumsOptions } from '../../api/types';
import {
  DEFAULT_ALBUM_FOLDER_TEMPLATE,
  DEFAULT_ARCHIVE_ALBUMS_FORM,
  albumFolderTemplate,
  getArchiveAlbumsErrors,
  isArchiveAlbumsFormValid,
  parseStoredArchiveAlbumsForm,
  sampleAlbumPath,
  serializeArchiveAlbumsForm,
  toArchiveAlbumsForm,
  toArchiveAlbumsOptions,
  supportsAlbumLookup,
  hasOptionalDate,
} from './options';

const chosen = { ...DEFAULT_ARCHIVE_ALBUMS_FORM, destination: 'Shelf' };

describe('archive albums options', () => {
  it('starts from the music root with a valid template and default sources', () => {
    expect(DEFAULT_ARCHIVE_ALBUMS_FORM.destination).toBe('');
    expect(isArchiveAlbumsFormValid(DEFAULT_ARCHIVE_ALBUMS_FORM)).toBe(true);
  });

  it('defaults to the server template and names one for every preset', () => {
    expect(albumFolderTemplate(DEFAULT_ARCHIVE_ALBUMS_FORM)).toBe(DEFAULT_ALBUM_FOLDER_TEMPLATE);
    expect(DEFAULT_ALBUM_FOLDER_TEMPLATE).toBe('{album_artist}/{album}');
    expect(albumFolderTemplate({ ...chosen, preset: 'album' })).toBe('{album} ({date})');
    expect(albumFolderTemplate({ ...chosen, preset: 'album_date_artist' })).toBe('{album} ({date}) - {album_artist}');
    expect(albumFolderTemplate({ ...chosen, preset: 'artist_album_date' })).toBe('{album_artist}/{album} ({date})');
    expect(albumFolderTemplate({ ...chosen, preset: 'custom', customTemplate: '{date}/{album}' })).toBe('{date}/{album}');
  });

  it('accepts only album artist, album and date in a custom template', () => {
    const custom = { ...chosen, preset: 'custom' as const };
    expect(getArchiveAlbumsErrors({ ...custom, customTemplate: '{album_artist}/{date} - {album}' }).template).toBeNull();
    expect(getArchiveAlbumsErrors({ ...custom, customTemplate: '{artist}/{album}' }).template).toEqual({
      code: 'unknownField',
      field: '{artist}',
    });
    expect(getArchiveAlbumsErrors({ ...custom, customTemplate: '{title}' }).template).toEqual({ code: 'unknownField', field: '{title}' });
    expect(getArchiveAlbumsErrors({ ...custom, customTemplate: '' }).template).toEqual({ code: 'empty' });
    expect(getArchiveAlbumsErrors({ ...custom, customTemplate: '{album}//x' }).template).toEqual({ code: 'invalidFolder' });
    expect(getArchiveAlbumsErrors({ ...custom, customTemplate: 'a\\b' }).template).toEqual({ code: 'pathSeparator' });
    expect(isArchiveAlbumsFormValid({ ...custom, customTemplate: '{track}' })).toBe(false);
  });

  it('ignores a stale custom template while a preset is chosen', () => {
    expect(isArchiveAlbumsFormValid({ ...chosen, preset: 'album', customTemplate: '{nope}' })).toBe(true);
  });

  it.each([
    ['artist without a date', { preset: 'artist_album', matchMode: 'relaxed' }, {
      directory_template: '{album_artist}/{album}',
      lookup_release_date: true,
      prefer_cache: true,
      catalogs: ['musicbrainz', 'discogs'],
      match_mode: 'relaxed',
    }],
    ['with a date, looked up', { preset: 'album_date_artist', catalogs: ['discogs', 'musicbrainz'] }, {
      directory_template: '{album} ({date}) - {album_artist}',
      lookup_release_date: true,
      prefer_cache: true,
      catalogs: ['discogs', 'musicbrainz'],
      match_mode: 'strict',
    }],
    ['with a date, defaulting to the configured sources', { preset: 'custom', customTemplate: '{date}/{album}' }, {
      directory_template: '{date}/{album}',
      lookup_release_date: true,
      prefer_cache: true,
      catalogs: ['musicbrainz', 'discogs'],
      match_mode: 'strict',
    }],
    ['with a date, offline', { preset: 'album', lookupAlbumInfo: false, matchMode: 'relaxed', catalogs: ['discogs'] }, {
      directory_template: '{album} ({date})',
      lookup_release_date: false,
    }],
    ['with neither information field', { preset: 'custom', customTemplate: '{album}', matchMode: 'relaxed' }, {
      directory_template: '{album}',
    }],
  ] as const)('sends sources and mode only when the template enables online lookup: %s', (_, form, expected) => {
    const options = toArchiveAlbumsOptions({ ...chosen, ...form, catalogs: 'catalogs' in form ? [...form.catalogs] : null }, ['musicbrainz', 'discogs']);
    expect(options).toEqual({ destination: 'Shelf', ...expected });
    expect(toArchiveAlbumsOptions(toArchiveAlbumsForm(options), ['musicbrainz', 'discogs'])).toEqual(options);
  });

  it('needs a usable choice of sources only while online lookup is relevant', () => {
    const dated = { ...chosen, preset: 'album' as const };
    expect(isArchiveAlbumsFormValid(dated, ['musicbrainz'])).toBe(true);
    for (const catalogs of [[], ['musicbrainz', 'musicbrainz'], ['discogs']] as const) {
      expect(isArchiveAlbumsFormValid({ ...dated, catalogs: [...catalogs] }, ['musicbrainz'])).toBe(false);
    }
    expect(isArchiveAlbumsFormValid({ ...dated, catalogs: [], lookupAlbumInfo: false })).toBe(true);
    expect(isArchiveAlbumsFormValid({ ...chosen, catalogs: [] })).toBe(false);
    expect(isArchiveAlbumsFormValid({ ...chosen, preset: 'custom', customTemplate: '{album}', catalogs: [] })).toBe(true);
  });

  it('detects either lookup field and gives the date hint only to the dated presets or their exact copies', () => {
    expect(supportsAlbumLookup({ ...chosen, preset: 'custom', customTemplate: '{album}/{date}' })).toBe(true);
    expect(supportsAlbumLookup({ ...chosen, preset: 'custom', customTemplate: '{date}/{title}' })).toBe(false);
    expect(supportsAlbumLookup(chosen)).toBe(true);
    for (const preset of ['artist_album_date', 'album_date_artist', 'album'] as const) {
      const copy = { ...chosen, preset: 'custom' as const, customTemplate: albumFolderTemplate({ ...chosen, preset }) };
      expect([hasOptionalDate({ ...chosen, preset }), hasOptionalDate(copy)]).toEqual([true, true]);
    }
    expect(hasOptionalDate({ ...chosen, preset: 'custom', customTemplate: '{date}/{album}' })).toBe(false);
  });

  it('rebuilds a form from saved options, recognizing presets and keeping other templates as custom', () => {
    const saved = (directory_template: string): ArchiveAlbumsOptions => ({ destination: 'Shelf', directory_template });
    expect(toArchiveAlbumsForm(saved('{album} ({date})'))).toMatchObject({ preset: 'album' });
    expect(toArchiveAlbumsForm(saved('{album} ({date}) - {album_artist}'))).toMatchObject({ preset: 'album_date_artist' });
    expect(toArchiveAlbumsForm(saved('{date}/{album}'))).toEqual({
      destination: 'Shelf',
      preset: 'custom',
      customTemplate: '{date}/{album}',
      lookupAlbumInfo: true,
      preferCache: true,
      matchMode: 'strict',
      catalogs: null,
    });
  });

  it('shows where a sample album folder would end up', () => {
    expect(sampleAlbumPath(chosen)).toBe('/Shelf/Example Artist/Example Album');
    expect(sampleAlbumPath({ ...DEFAULT_ARCHIVE_ALBUMS_FORM, preset: 'artist_album_date' })).toBe(
      '/Example Artist/Example Album (2020)',
    );
    expect(sampleAlbumPath({ ...chosen, destination: '', preset: 'album' })).toBe('/Example Album (2020)');
    expect(sampleAlbumPath({ ...chosen, destination: '', preset: 'album_date_artist' })).toBe('/Example Album (2020) - Example Artist');
  });

  it('falls back to defaults for unreadable stored values', () => {
    expect(parseStoredArchiveAlbumsForm(undefined)).toEqual(DEFAULT_ARCHIVE_ALBUMS_FORM);
    expect(parseStoredArchiveAlbumsForm('{not json')).toEqual(DEFAULT_ARCHIVE_ALBUMS_FORM);
    expect(parseStoredArchiveAlbumsForm('{"destination":3,"preset":"x","customTemplate":4}')).toEqual(DEFAULT_ARCHIVE_ALBUMS_FORM);
    expect(parseStoredArchiveAlbumsForm(JSON.stringify(chosen))).toEqual(chosen);
  });

  it('remembers the destination, the preset and the lookup switch, and nothing else', () => {
    const form = { ...chosen, preset: 'album' as const, lookupAlbumInfo: false, matchMode: 'relaxed' as const, preferCache: false, customTemplate: '{date}', catalogs: ['discogs' as const] };
    expect(JSON.parse(serializeArchiveAlbumsForm(form))).toEqual({ destination: 'Shelf', preset: 'album', lookupReleaseDate: false });
    expect(parseStoredArchiveAlbumsForm(serializeArchiveAlbumsForm(form))).toEqual({
      ...DEFAULT_ARCHIVE_ALBUMS_FORM,
      destination: 'Shelf',
      preset: 'album',
      lookupAlbumInfo: false,
    });
    expect(parseStoredArchiveAlbumsForm('{"destination":"Shelf"}').lookupAlbumInfo).toBe(true);
    expect(parseStoredArchiveAlbumsForm('{"lookupReleaseDate":"no"}').lookupAlbumInfo).toBe(true);
  });
});
