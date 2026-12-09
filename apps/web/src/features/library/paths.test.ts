import { describe, expect, it } from 'vitest';
import { baseName, commonDirectory, parentPath, pathSegments, scopeDirectoryFor, splitFilePath } from './paths';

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

  it('finds the deepest folder that contains every file', () => {
    expect(commonDirectory(['Archive/A/1.flac', 'Archive/A/2.flac'])).toBe('Archive/A');
    expect(commonDirectory(['Archive/A/1.flac', 'Archive/B/2.flac'])).toBe('Archive');
    expect(commonDirectory(['Inbox/1.flac', 'Archive/B/2.flac'])).toBe('');
    expect(commonDirectory(['Inbox/1.flac', 'Inbox2/2.flac'])).toBe('');
    expect(commonDirectory(['Inbox/a/1.flac', 'Inbox/a.flac'])).toBe('Inbox');
    expect(commonDirectory(['1.flac'])).toBe('');
    expect(commonDirectory([])).toBe('');
  });

  it('keeps the source folder only while every selected file is inside it', () => {
    expect(scopeDirectoryFor('Inbox', ['Inbox/1.flac', 'Inbox/deep/2.flac'])).toBe('Inbox');
    expect(scopeDirectoryFor('', ['Inbox/1.flac', 'Archive/2.flac'])).toBe('');
    expect(scopeDirectoryFor('Inbox', ['Inbox/1.flac', 'Archive/Artist/2.flac'])).toBe('');
    expect(scopeDirectoryFor('Inbox', ['Archive/A/1.flac', 'Archive/A/2.flac'])).toBe('Archive/A');
    expect(scopeDirectoryFor('Inbox', ['Inbox2/1.flac'])).toBe('Inbox2');
  });
});
