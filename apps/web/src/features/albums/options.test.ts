import { describe, expect, it } from 'vitest';
import {
  DEFAULT_GROUP_ALBUMS_FORM,
  isGroupAlbumsFormValid,
  parseStoredGroupAlbumsForm,
  serializeGroupAlbumsForm,
  toGroupAlbumsForm,
  toGroupAlbumsOptions,
} from './options';

describe('group-into-albums options', () => {
  it('requires a destination but accepts the music root', () => {
    expect(isGroupAlbumsFormValid(DEFAULT_GROUP_ALBUMS_FORM)).toBe(false);
    expect(isGroupAlbumsFormValid({ ...DEFAULT_GROUP_ALBUMS_FORM, destination: '' })).toBe(true);
  });

  it('treats an empty extra folder as the music root and keeps it only while links are on', () => {
    const form = { destination: 'Albums', linkOtherReleases: true, additionalDirectory: '' };
    expect(isGroupAlbumsFormValid(form)).toBe(true);
    expect(toGroupAlbumsOptions(form).additional_directory).toBe('');
    expect(toGroupAlbumsOptions({ ...form, linkOtherReleases: false }).additional_directory).toBeNull();
    expect(toGroupAlbumsForm({ destination: 'Albums', link_other_releases: true, additional_directory: '' }).additionalDirectory).toBe('');
  });

  it('sends the extra folder only while links are on', () => {
    const form = { destination: 'Albums', linkOtherReleases: true, additionalDirectory: 'Mixes/Best Of' };
    expect(toGroupAlbumsOptions(form)).toEqual({
      destination: 'Albums',
      link_other_releases: true,
      additional_directory: 'Mixes/Best Of',
    });
    expect(toGroupAlbumsOptions({ ...form, linkOtherReleases: false })).toEqual({
      destination: 'Albums',
      link_other_releases: false,
      additional_directory: null,
    });
  });

  it('rebuilds a form from saved options and fills in omitted fields', () => {
    expect(toGroupAlbumsForm({ destination: 'Albums' })).toEqual({
      destination: 'Albums',
      linkOtherReleases: false,
      additionalDirectory: null,
    });
    expect(toGroupAlbumsForm({ destination: '', link_other_releases: true, additional_directory: 'Mixes' })).toEqual({
      destination: '',
      linkOtherReleases: true,
      additionalDirectory: 'Mixes',
    });
  });

  it('stores the destination and link choice but never the extra folder', () => {
    const stored = serializeGroupAlbumsForm({ destination: 'Albums', linkOtherReleases: true, additionalDirectory: 'Mixes' });
    expect(parseStoredGroupAlbumsForm(stored)).toEqual({ destination: 'Albums', linkOtherReleases: true, additionalDirectory: null });
  });

  it('falls back to defaults for unreadable stored values', () => {
    expect(parseStoredGroupAlbumsForm(undefined)).toEqual(DEFAULT_GROUP_ALBUMS_FORM);
    expect(parseStoredGroupAlbumsForm('{not json')).toEqual(DEFAULT_GROUP_ALBUMS_FORM);
    expect(parseStoredGroupAlbumsForm('{"destination":3,"linkOtherReleases":"yes"}')).toEqual(DEFAULT_GROUP_ALBUMS_FORM);
  });
});
