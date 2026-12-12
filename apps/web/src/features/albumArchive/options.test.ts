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
  toArchiveAlbumsForm,
  toArchiveAlbumsOptions,
} from './options';

const chosen = { ...DEFAULT_ARCHIVE_ALBUMS_FORM, destination: 'Shelf' };

describe('archive albums options', () => {
  it('requires a destination but accepts the music root', () => {
    expect(isArchiveAlbumsFormValid(DEFAULT_ARCHIVE_ALBUMS_FORM)).toBe(false);
    expect(isArchiveAlbumsFormValid({ ...DEFAULT_ARCHIVE_ALBUMS_FORM, destination: '' })).toBe(true);
  });

  it('defaults to the server template and names one for every preset', () => {
    expect(albumFolderTemplate(DEFAULT_ARCHIVE_ALBUMS_FORM)).toBe(DEFAULT_ALBUM_FOLDER_TEMPLATE);
    expect(DEFAULT_ALBUM_FOLDER_TEMPLATE).toBe('{album_artist}/{album}');
    expect(albumFolderTemplate({ ...chosen, preset: 'album' })).toBe('{album} ({date})');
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

  it('sends the destination and the template of the chosen preset', () => {
    expect(toArchiveAlbumsOptions(chosen)).toEqual({ destination: 'Shelf', directory_template: '{album_artist}/{album}' });
    expect(toArchiveAlbumsOptions({ ...chosen, destination: '', preset: 'album' })).toEqual({
      destination: '',
      directory_template: '{album} ({date})',
    });
  });

  it('rebuilds a form from saved options, recognizing presets and keeping other templates as custom', () => {
    expect(toArchiveAlbumsForm({ destination: 'Shelf' } as ArchiveAlbumsOptions)).toMatchObject({ destination: 'Shelf', preset: 'artist_album' });
    expect(toArchiveAlbumsForm({ destination: 'Shelf', directory_template: '{album} ({date})' })).toMatchObject({ preset: 'album' });
    expect(toArchiveAlbumsForm({ destination: 'Shelf', directory_template: '{album}' })).toEqual({
      destination: 'Shelf',
      preset: 'custom',
      customTemplate: '{album}',
    });
    expect(toArchiveAlbumsForm({ destination: '', directory_template: '{date}/{album}' })).toEqual({
      destination: '',
      preset: 'custom',
      customTemplate: '{date}/{album}',
    });
  });

  it('shows where a sample album folder would end up', () => {
    expect(sampleAlbumPath(chosen, '[destination]')).toBe('/Shelf/Example Artist/Example Album');
    expect(sampleAlbumPath({ ...DEFAULT_ARCHIVE_ALBUMS_FORM, preset: 'artist_album_date' }, '[destination]')).toBe(
      '/[destination]/Example Artist/Example Album (2020)',
    );
    expect(sampleAlbumPath({ ...chosen, destination: '', preset: 'album' }, '[destination]')).toBe('/Example Album (2020)');
  });

  it('falls back to defaults for unreadable stored values', () => {
    expect(parseStoredArchiveAlbumsForm(undefined)).toEqual(DEFAULT_ARCHIVE_ALBUMS_FORM);
    expect(parseStoredArchiveAlbumsForm('{not json')).toEqual(DEFAULT_ARCHIVE_ALBUMS_FORM);
    expect(parseStoredArchiveAlbumsForm('{"destination":3,"preset":"x","customTemplate":4}')).toEqual(DEFAULT_ARCHIVE_ALBUMS_FORM);
    expect(parseStoredArchiveAlbumsForm(JSON.stringify(chosen))).toEqual(chosen);
  });
});
