import { describe, expect, it } from 'vitest';
import { checkScanPath, prefillPath } from './path';

describe('scan path', () => {
  it('accepts a root-relative path and trims the text around it', () => {
    expect(checkScanPath('  Artist/Album/01 Track.flac ')).toEqual({ path: 'Artist/Album/01 Track.flac' });
    expect(checkScanPath('single.flac')).toEqual({ path: 'single.flac' });
  });

  it.each([
    ['', 'required'],
    ['   ', 'required'],
    ['/Artist/a.flac', 'absolute'],
    ['\\Artist\\a.flac', 'absolute'],
    ['Artist\\a.flac', 'invalid'],
    ['Artist//a.flac', 'invalid'],
    ['Artist/', 'invalid'],
    ['./a.flac', 'invalid'],
    ['Artist/../a.flac', 'invalid'],
    ['Artist/a\u0000.flac', 'invalid'],
  ] as const)('rejects %j as %s', (input, problem) => {
    expect(checkScanPath(input)).toEqual({ problem });
  });

  it('starts the field in the current folder', () => {
    expect(prefillPath('')).toBe('');
    expect(prefillPath('Jazz/Coltrane')).toBe('Jazz/Coltrane/');
  });
});
