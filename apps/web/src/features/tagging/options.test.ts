import { describe, expect, it } from 'vitest';
import { DEFAULT_TAGGING_OPTIONS, normalizeTagging, parseStoredTaggingOptions, withCatalog } from './options';

describe('parseStoredTaggingOptions', () => {
  it('defaults to strict matching that only fills missing tags', () => {
    expect(DEFAULT_TAGGING_OPTIONS).toEqual({ match_mode: 'strict', overwrite: false });
    expect(parseStoredTaggingOptions(undefined)).toEqual(DEFAULT_TAGGING_OPTIONS);
    expect(parseStoredTaggingOptions('not json')).toEqual(DEFAULT_TAGGING_OPTIONS);
  });

  it('keeps valid stored values and replaces invalid ones individually', () => {
    expect(parseStoredTaggingOptions('{"match_mode":"relaxed","overwrite":true}')).toEqual({
      match_mode: 'relaxed',
      overwrite: true,
    });
    expect(parseStoredTaggingOptions('{"match_mode":"loose","overwrite":true}')).toEqual({
      match_mode: 'strict',
      overwrite: true,
    });
    expect(parseStoredTaggingOptions('{"match_mode":"relaxed","overwrite":"yes"}')).toEqual({
      match_mode: 'relaxed',
      overwrite: false,
    });
  });
});

describe('tagging catalog', () => {
  it('leaves the default catalog out of every options object', () => {
    expect(withCatalog(DEFAULT_TAGGING_OPTIONS, 'musicbrainz')).toEqual({ match_mode: 'strict', overwrite: false });
    expect(withCatalog({ ...DEFAULT_TAGGING_OPTIONS, catalog: 'qqmusic' }, 'musicbrainz')).not.toHaveProperty('catalog');
    expect(normalizeTagging({ match_mode: 'relaxed', catalog: 'musicbrainz' })).toEqual({ match_mode: 'relaxed', overwrite: false });
    expect(normalizeTagging({ catalog: null })).toEqual(DEFAULT_TAGGING_OPTIONS);
    expect(normalizeTagging(undefined)).toEqual(DEFAULT_TAGGING_OPTIONS);
  });

  it('selects every non-default catalog and ignores unknown names', () => {
    for (const catalog of ['qqmusic', 'netease', 'kugou', 'migu', 'kuwo', 'discogs']) {
      expect(withCatalog(DEFAULT_TAGGING_OPTIONS, catalog)).toEqual({ ...DEFAULT_TAGGING_OPTIONS, catalog });
    }
    expect(withCatalog(DEFAULT_TAGGING_OPTIONS, 'spotify')).toEqual(DEFAULT_TAGGING_OPTIONS);
  });

  it('remembers a stored catalog only when it is present and known', () => {
    expect(parseStoredTaggingOptions('{"match_mode":"strict","overwrite":false,"catalog":"netease"}')).toEqual({
      match_mode: 'strict',
      overwrite: false,
      catalog: 'netease',
    });
    expect(parseStoredTaggingOptions('{"match_mode":"strict","overwrite":false,"catalog":"musicbrainz"}')).toEqual(DEFAULT_TAGGING_OPTIONS);
    expect(parseStoredTaggingOptions('{"match_mode":"strict","overwrite":false,"catalog":"unknown"}')).toEqual(DEFAULT_TAGGING_OPTIONS);
    expect(parseStoredTaggingOptions('{"match_mode":"strict","overwrite":false}')).not.toHaveProperty('catalog');
  });
});
