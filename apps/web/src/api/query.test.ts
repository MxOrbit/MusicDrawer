import { describe, expect, it } from 'vitest';
import { queryFields } from './query';

describe('query fields', () => {
  it('names each tag filter and keeps numbers numeric', () => {
    expect(
      queryFields({
        directory: '',
        q: '  blue  ',
        conditions: [
          { field: 'album_artist', value: 'Miles Davis' },
          { field: 'disc', value: '2' },
          { field: 'track', value: '07' },
        ],
        includeUnchanged: true,
      }),
    ).toEqual({ directory: '', q: 'blue', album_artist: 'Miles Davis', disc: 2, track: 7, include_unchanged: true });
  });

  it('leaves out everything that is not set', () => {
    expect(queryFields({ q: ' ', conditions: [] })).toEqual({});
    expect(queryFields({ q: '', conditions: [{ field: 'track', value: 'x' }] })).toEqual({});
  });
});
