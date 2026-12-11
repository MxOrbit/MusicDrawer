import { describe, expect, it } from 'vitest';
import { libraryHref } from './FolderTree';

describe('library addresses', () => {
  it('names the root explicitly, so it differs from a bare address that returns to the last folder', () => {
    expect(libraryHref('')).toBe('/?dir=');
    expect(new URLSearchParams(libraryHref('').split('?')[1]).get('dir')).toBe('');
    expect(new URLSearchParams('').get('dir')).toBeNull();
  });

  it('encodes nested folders', () => {
    const href = libraryHref('Jazz & Blues/Coltrane');
    expect(new URLSearchParams(href.split('?')[1]).get('dir')).toBe('Jazz & Blues/Coltrane');
  });
});
