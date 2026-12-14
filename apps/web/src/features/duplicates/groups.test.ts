import { describe, expect, it } from 'vitest';
import { makeGroup } from '../../test/duplicates';
import { activeFiles, defaultDeletion, matchesOf, parseMatchFilter, unprotectedCopies, visibleFiles } from './groups';

const a = 'Music/a.flac';
const b = 'Music/b.flac';
const c = 'Music/c.mp3';
const d = 'Music/d.mp3';

describe('match filters', () => {
  it('falls back to all for unknown values', () => {
    expect(parseMatchFilter(null)).toBe('all');
    expect(parseMatchFilter('other')).toBe('all');
    expect(parseMatchFilter('weak')).toBe('weak');
  });

  it('shows only the files of pairs that qualify', () => {
    const group = makeGroup([a, b, c], [[a, b, 'identical_file'], [a, c, 'similar_audio']]);
    expect(visibleFiles(group, 'all').map((file) => file.path)).toEqual([a, b, c]);
    expect(visibleFiles(group, 'strict').map((file) => file.path)).toEqual([a, b]);
    expect(visibleFiles(group, 'weak').map((file) => file.path)).toEqual([a, c]);
    expect(matchesOf(group, 'strict', a)).toEqual([{ other: b, evidence: 'identical_file' }]);
    expect(matchesOf(group, 'all', a)).toHaveLength(2);
  });

  it('leaves out copies that are already deleted from the active files', () => {
    const group = makeGroup([a, b], [[a, b, 'identical_pcm']], { deleted: [b], state: 'resolved' });
    expect(activeFiles(group, 'all').map((file) => file.path)).toEqual([a]);
  });
});

describe('default deletion', () => {
  it('preselects only existing copies with strict evidence directly to the recommendation', () => {
    const group = makeGroup([a, b, c], [[a, b, 'identical_file'], [a, c, 'similar_audio']]);
    expect([...defaultDeletion(group, 'all')]).toEqual([b]);
  });

  it('leaves the Weak filter and groups without a visible recommendation unselected', () => {
    const group = makeGroup([a, b, c, d], [[a, b, 'identical_file'], [c, d, 'similar_audio']], { recommended: a });
    expect([...defaultDeletion(group, 'weak')]).toEqual([]);
    expect([...defaultDeletion(group, 'all')]).toEqual([b]);
    const weakRecommendation = makeGroup([a, b, c], [[a, b, 'identical_pcm'], [b, c, 'similar_audio']], { recommended: c });
    expect(defaultDeletion(weakRecommendation, 'strict').size).toBe(0);
    expect(defaultDeletion(weakRecommendation, 'all').size).toBe(0);
  });

  it('never preselects a copy through a chain of other matches', () => {
    const group = makeGroup([a, b, c, d], [[a, b, 'identical_file'], [b, c, 'identical_file'], [c, d, 'identical_file']]);
    const deletion = defaultDeletion(group, 'all');
    expect([...deletion]).toEqual([b]);
    expect(unprotectedCopies(group, 'all', deletion)).toEqual([]);
  });

  it('never proposes a copy whose only match was deleted earlier', () => {
    const group = makeGroup([a, b], [[a, b, 'identical_file']], { deleted: [a], recommended: a });
    expect(defaultDeletion(group, 'all').size).toBe(0);
    expect(defaultDeletion(makeGroup([a, b], [[a, b, 'identical_pcm']], { deleted: [b] }), 'all').size).toBe(0);
  });
});

describe('protected copies', () => {
  const group = makeGroup([a, b, c], [[a, b, 'identical_file'], [a, c, 'similar_audio']]);

  it('accepts a deletion that leaves a direct match behind', () => {
    expect(unprotectedCopies(group, 'all', new Set([b, c]))).toEqual([]);
  });

  it('flags copies whose direct matches are all deleted', () => {
    expect(unprotectedCopies(group, 'all', new Set([a, c]))).toEqual([c]);
    expect(unprotectedCopies(group, 'all', new Set([a, b, c]))).toEqual([a, b, c]);
    expect(unprotectedCopies(group, 'all', new Set([a, b]))).toEqual([b]);
  });

  it('counts only matches that qualify for the filter', () => {
    expect(unprotectedCopies(group, 'strict', new Set([c]))).toEqual([c]);
    expect(unprotectedCopies(group, 'weak', new Set([b]))).toEqual([b]);
  });
});
