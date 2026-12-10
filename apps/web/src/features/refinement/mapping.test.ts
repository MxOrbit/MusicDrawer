import { describe, expect, it } from 'vitest';
import { normalizeTags } from '../../api/refinement';
import { duplicateTracks, fillInOrder, normalizeText, sameName, releaseEvidence, suggestAssignment, trackEvidence, type LocalTrack } from './mapping';

const remote = (title: string, track: number, disc: number | null = null) => normalizeTags({ title, track, disc, artist: 'Band' });
const local = (path: string, title: string, track: number | null = null, disc: number | null = null): LocalTrack => ({
  path,
  title,
  artist: '',
  track,
  disc,
});

const release = [remote('Intro', 1), remote("Don't Stop", 2), remote('Outro', 3)];

describe('normalizeText', () => {
  it('ignores case, accents and punctuation', () => {
    expect(normalizeText("Don't  Stop!")).toBe(normalizeText('dont stop'));
    expect(normalizeText('Café')).toBe('cafe');
    expect(normalizeText('夜に駆ける')).toBe('夜に駆ける');
  });
});

describe('names made of symbols', () => {
  it('never match blank names and compare symbol-only names as written', () => {
    expect(sameName('', '')).toBe(false);
    expect(sameName(' ', '?!')).toBe(false);
    expect(sameName('♪', '♪')).toBe(true);
    expect(sameName('?!', '!?')).toBe(false);
    expect(sameName('!!!', 'Intro')).toBe(false);
  });

  it('does not suggest an untitled file for a release track without letters', () => {
    const symbols = [normalizeTags({ title: '...', track: 1 }), normalizeTags({ title: '♪', track: 2 })];
    expect(suggestAssignment([local('a', '')], symbols)).toEqual([null]);
    expect(suggestAssignment([local('a', '♪')], symbols)).toEqual([1]);
    expect(trackEvidence({ path: 'a', title: '', artist: '', track: null, disc: null }, normalizeTags({ title: '...' }))).toEqual([]);
  });
});

describe('suggestAssignment', () => {
  it('maps files by title and leaves unknown titles unmapped', () => {
    const locals = [local('a', 'outro'), local('b', 'DONT STOP'), local('c', 'Something else')];
    expect(suggestAssignment(locals, release)).toEqual([2, 1, null]);
  });

  it('never maps by position when the file has a different title', () => {
    expect(suggestAssignment([local('a', 'Unrelated', 1)], release)).toEqual([null]);
  });

  it('maps untitled files by disc and track position only', () => {
    const twoDiscs = [remote('One', 1, 1), remote('Two', 1, 2)];
    expect(suggestAssignment([local('a', '', 1, 2), local('b', '', 1, null)], twoDiscs)).toEqual([1, 0]);
    expect(suggestAssignment([local('a', '', null)], twoDiscs)).toEqual([null]);
  });

  it('leaves both files unmapped when they claim the same release track', () => {
    expect(suggestAssignment([local('a', 'Intro'), local('b', 'intro')], release)).toEqual([null, null]);
  });

  it('uses the position to tell apart release tracks with the same title', () => {
    const repeated = [remote('Interlude', 2), remote('Interlude', 5)];
    expect(suggestAssignment([local('a', 'Interlude', 5)], repeated)).toEqual([1]);
    expect(suggestAssignment([local('a', 'Interlude')], repeated)).toEqual([null]);
  });
});

describe('manual assignment helpers', () => {
  it('fills unmapped files with unused tracks in list order only when asked', () => {
    expect(fillInOrder([null, 1, null], 3)).toEqual([0, 1, 2]);
    expect(fillInOrder([null, null], 1)).toEqual([0, null]);
  });

  it('finds release tracks that more than one file uses', () => {
    expect([...duplicateTracks([0, 1, 0, null])]).toEqual([0]);
  });
});

describe('evidence', () => {
  it('lists why a file fits a release track', () => {
    const evidence = trackEvidence({ path: 'a', title: 'intro', artist: 'band', track: 1, disc: null }, remote('Intro', 1));
    expect(evidence).toEqual(['title', 'artist', 'track']);
  });

  it('compares a search result with the local album', () => {
    const summary = { source: 'musicbrainz' as const, id: '1', title: 'My Album', artist: 'Band', date: '2020-05-01' };
    expect(releaseEvidence(summary, { album: 'my album', artist: 'BAND', year: '2020', fileCount: 3 }, 3)).toEqual([
      'album',
      'artist',
      'year',
      'track_count',
    ]);
    expect(releaseEvidence(summary, { album: 'Other', artist: '', year: '', fileCount: 2 }, 3)).toEqual([]);
  });
});
