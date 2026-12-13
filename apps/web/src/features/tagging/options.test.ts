import { describe, expect, it } from 'vitest';
import { defaultTaggingOptions, isTaggingValid, normalizeTagging } from './options';

describe('tagging options', () => {
  it('starts with all writable fields, strict matching and only configured default catalogs', () => {
    const fields = ['title', 'artist', 'album', 'album_artist', 'date', 'track', 'disc', 'recording_id', 'release_id', 'lyrics', 'artwork'];
    expect(defaultTaggingOptions(['musicbrainz', 'qqmusic'])).toEqual({
      match_mode: 'strict',
      overwrite: false,
      prefer_cache: true,
      catalogs: ['musicbrainz'],
      fields,
    });
    expect(defaultTaggingOptions(['discogs', 'qqmusic', 'musicbrainz']).catalogs).toEqual(['musicbrainz', 'discogs']);
  });

  it('preserves saved arrays and fills in only omitted settings', () => {
    expect(normalizeTagging({ catalogs: ['qqmusic', 'musicbrainz'], fields: ['lyrics'], prefer_cache: false }, ['musicbrainz', 'discogs'])).toEqual({
      match_mode: 'strict',
      overwrite: false,
      prefer_cache: false,
      catalogs: ['qqmusic', 'musicbrainz'],
      fields: ['lyrics'],
    });
    expect(normalizeTagging({ fields: [] }).fields).toEqual([]);
  });

  it('requires unique fields and available sources', () => {
    const defaults = defaultTaggingOptions(['musicbrainz', 'discogs']);
    expect(isTaggingValid(defaults, ['discogs', 'musicbrainz'])).toBe(true);
    expect(isTaggingValid(defaults, ['musicbrainz'])).toBe(false);
    expect(isTaggingValid({ ...defaults, catalogs: [] })).toBe(false);
    expect(isTaggingValid({ ...defaults, fields: [] })).toBe(false);
    expect(isTaggingValid({ ...defaults, catalogs: ['musicbrainz', 'musicbrainz'] })).toBe(false);
    expect(isTaggingValid({ ...defaults, fields: ['lyrics', 'lyrics'] })).toBe(false);
  });
});
