import { describe, expect, it } from 'vitest';
import { baseName, parentPath, pathSegments, splitFilePath } from './paths';

describe('paths', () => {
  it('splits file paths', () => {
    expect(splitFilePath('a/b/c.flac')).toEqual({ directory: 'a/b', name: 'c.flac' });
    expect(splitFilePath('c.flac')).toEqual({ directory: '', name: 'c.flac' });
    expect(splitFilePath('/music/c.flac')).toEqual({ directory: '/music', name: 'c.flac' });
  });

  it('derives parents and breadcrumbs', () => {
    expect(parentPath('a/b/c')).toBe('a/b');
    expect(parentPath('a')).toBe('');
    expect(pathSegments('a/b')).toEqual([
      { name: 'a', path: 'a' },
      { name: 'b', path: 'a/b' },
    ]);
    expect(baseName('a/b/c')).toBe('c');
  });
});
