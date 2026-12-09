import { describe, expect, it } from 'vitest';
import { DEFAULT_TAGGING_OPTIONS, parseStoredTaggingOptions } from './options';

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
