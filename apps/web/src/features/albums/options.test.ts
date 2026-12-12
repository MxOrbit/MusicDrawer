import { describe, expect, it } from 'vitest';
import {
  DEFAULT_GROUP_ALBUMS_FORM,
  parseStoredGroupAlbumsForm,
  serializeGroupAlbumsForm,
  toGroupAlbumsForm,
  toGroupAlbumsOptions,
} from './options';

describe('group-into-albums options', () => {
  it('defaults to the first album only and sends no extra folder', () => {
    expect(DEFAULT_GROUP_ALBUMS_FORM).toEqual({ destination: '', releaseMode: 'first', additionalDirectory: null });
    expect(toGroupAlbumsOptions(DEFAULT_GROUP_ALBUMS_FORM)).toEqual({
      destination: '',
      release_mode: 'first',
      additional_directory: null,
    });
  });

  it('keeps the music root as an explicit extra folder only in link mode', () => {
    const form = { destination: 'Albums', releaseMode: 'link' as const, additionalDirectory: '' };
    expect(toGroupAlbumsOptions(form).additional_directory).toBe('');
    expect(toGroupAlbumsOptions({ ...form, additionalDirectory: 'Mixes/Best Of' }).additional_directory).toBe('Mixes/Best Of');
    expect(toGroupAlbumsOptions({ ...form, additionalDirectory: null }).additional_directory).toBeNull();
  });

  it('sends no extra folder in the first and copy modes but leaves it in the form', () => {
    for (const releaseMode of ['first', 'copy'] as const) {
      expect(toGroupAlbumsOptions({ destination: 'Albums', releaseMode, additionalDirectory: 'Mixes' })).toEqual({
        destination: 'Albums',
        release_mode: releaseMode,
        additional_directory: null,
      });
    }
  });

  it('rebuilds the form from saved options', () => {
    expect(toGroupAlbumsForm({ destination: 'Albums', release_mode: 'first' })).toEqual({ destination: 'Albums', releaseMode: 'first', additionalDirectory: null });
    expect(toGroupAlbumsForm({ destination: 'Albums', release_mode: 'copy', additional_directory: 'Mixes' })).toEqual({
      destination: 'Albums',
      releaseMode: 'copy',
      additionalDirectory: null,
    });
    expect(toGroupAlbumsForm({ destination: '', release_mode: 'link', additional_directory: '' }).additionalDirectory).toBe('');
    expect(toGroupAlbumsForm({ destination: '', release_mode: 'link', additional_directory: null }).additionalDirectory).toBeNull();
    expect(toGroupAlbumsForm({ destination: '', release_mode: 'link', additional_directory: 'Mixes' })).toEqual({
      destination: '',
      releaseMode: 'link',
      additionalDirectory: 'Mixes',
    });
  });

  it('remembers the destination and release mode but never the extra folder', () => {
    const stored = serializeGroupAlbumsForm({ destination: 'Albums', releaseMode: 'copy', additionalDirectory: 'Mixes' });
    expect(stored).toBe(JSON.stringify({ destination: 'Albums', releaseMode: 'copy' }));
    expect(parseStoredGroupAlbumsForm(stored)).toEqual({ destination: 'Albums', releaseMode: 'copy', additionalDirectory: null });
  });

  it('restores a choice remembered before the three-way setting existed', () => {
    expect(parseStoredGroupAlbumsForm('{"destination":"Albums","linkOtherReleases":true}')).toEqual({
      destination: 'Albums',
      releaseMode: 'link',
      additionalDirectory: null,
    });
    expect(parseStoredGroupAlbumsForm('{"destination":"Albums","linkOtherReleases":false}').releaseMode).toBe('first');
  });

  it('falls back to the defaults for missing or unusable values', () => {
    expect(parseStoredGroupAlbumsForm(undefined)).toEqual(DEFAULT_GROUP_ALBUMS_FORM);
    expect(parseStoredGroupAlbumsForm('{not json')).toEqual(DEFAULT_GROUP_ALBUMS_FORM);
    expect(parseStoredGroupAlbumsForm('{"destination":3,"releaseMode":"hard"}')).toEqual(DEFAULT_GROUP_ALBUMS_FORM);
  });
});
