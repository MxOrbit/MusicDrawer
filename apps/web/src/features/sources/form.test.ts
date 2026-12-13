import { describe, expect, it } from 'vitest';
import type { Catalog } from '../../api/refinement';
import type { ArchiveAlbumsOptions, SourceAction } from '../../api/types';
import { makeSource } from '../../test/fakeApi';
import { defaultTaggingOptions } from '../tagging/options';
import {
  createSourceForm,
  getSourceFormErrors,
  needsSourceList,
  sourceToForm,
  toSourceConfig,
} from './form';
import { folderScope } from './scope';

const tagging = defaultTaggingOptions(['musicbrainz', 'discogs']);
const schedules = [{ time: '04:30', timezone: 'Asia/Shanghai' }, { time: '14:00', timezone: 'UTC' }];

describe('source form', () => {
  it('starts at the music root without triggers and with a five-minute write grace period', () => {
    const form = createSourceForm();
    expect(Object.values(form.rules).every((rule) => rule.enabled)).toBe(true);
    expect(toSourceConfig(form)).toEqual({
      directory: '',
      watch: false,
      watch_quiet_seconds: 10,
      grace_seconds: 300,
      actions: [],
    });
  });

  it('remembers disabled actions without requiring unused destinations or tag providers', () => {
    const form = createSourceForm();
    form.rules.archive_albums = { ...form.rules.archive_albums, enabled: false };
    form.rules.tag = { ...form.rules.tag, enabled: false };
    expect(getSourceFormErrors(form, tagging, [])).toEqual({ grace: false, quiet: false, actions: [] });
    const config = toSourceConfig({ ...form, directory: 'Inbox' });
    expect(config.actions).toEqual([]);
    expect(config.disabled_unconfigured_actions).toEqual(['tag', 'archive_albums']);
    const reopened = sourceToForm(makeSource(config));
    expect(reopened.rules.archive_albums.enabled).toBe(false);
    expect(reopened.rules.rename.enabled).toBe(true);
    reopened.rules.tag = { ...reopened.rules.tag, enabled: true };
    expect(toSourceConfig({ ...reopened, directory: 'Inbox' }).disabled_unconfigured_actions).toEqual(['archive_albums']);
  });

  it('round-trips action options and separate schedules, including retained disabled rules', () => {
    const actions: SourceAction[] = [
      { kind: 'scan' },
      { kind: 'tag', tagging: { ...tagging, catalogs: ['discogs', 'musicbrainz'], fields: ['lyrics', 'artwork'] } },
      { kind: 'rename', options: { album_template: '{title}', loose_template: '{artist}' } },
      {
        kind: 'archive_tracks',
        archive: { destination: 'Shelf', directory_template: '{artist}/{album}', filename_template: '{title}', include_album_tracks: true },
      },
      { kind: 'group_albums', group_albums: { destination: '', release_mode: 'link', additional_directory: '' } },
      { kind: 'archive_albums', archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}', lookup_release_date: true, prefer_cache: true, catalogs: ['musicbrainz'], match_mode: 'relaxed' } },
      { kind: 'find_duplicates', duplicates: { include_weak: true } },
    ];
    const source = makeSource({
      directory: '',
      watch: true,
      watch_quiet_seconds: 25,
      grace_seconds: 0,
      actions: actions.map((action) => ({
        action,
        enabled: action.kind !== 'rename',
        on_discovery: action.kind === 'tag' || action.kind === 'rename',
        scope: action.kind === 'tag' ? 'whole_directory' : 'incremental',
        schedules: action.kind === 'tag' || action.kind === 'rename' ? schedules : [],
      })),
    });
    const form = sourceToForm(source);
    const config = toSourceConfig(form);
    expect(config).toEqual(source.config);
    expect(form.includeExisting).toBe(false);
  });

  it('keeps lookup, mode and source order of an album rule through saving and reopening, and checks them', () => {
    const available: Catalog[] = ['musicbrainz', 'discogs'];
    for (const archive_albums of [
      { destination: 'Shelf', directory_template: '{album_artist}/{album}', lookup_release_date: true, prefer_cache: false, catalogs: ['discogs', 'musicbrainz'], match_mode: 'relaxed' },
      { destination: 'Shelf', directory_template: '{album} ({date}) - {album_artist}', lookup_release_date: false },
    ] satisfies ArchiveAlbumsOptions[]) {
      const rule = { action: { kind: 'archive_albums' as const, archive_albums }, enabled: true, schedules: [], on_discovery: false, scope: 'incremental' as const };
      const source = makeSource({ directory: 'Inbox', actions: [rule] });
      expect(toSourceConfig(sourceToForm(source), tagging, available)).toEqual(source.config);
    }

    const form = createSourceForm();
    form.rules.archive_albums = { ...form.rules.archive_albums, editedOptions: true };
    form.archiveAlbums = { ...form.archiveAlbums, preset: 'album' };
    expect(toSourceConfig({ ...form, directory: 'Inbox' }, tagging, available).actions?.[0]?.action).toMatchObject({
      archive_albums: { lookup_release_date: true, catalogs: ['musicbrainz', 'discogs'] },
    });
    expect(needsSourceList(form)).toBe(true);
    const errors = (archiveAlbums: Partial<typeof form.archiveAlbums>) =>
      getSourceFormErrors({ ...form, archiveAlbums: { ...form.archiveAlbums, ...archiveAlbums } }, tagging, ['musicbrainz']).actions;
    expect([errors({}), errors({ catalogs: [] }), errors({ catalogs: ['kugou'] }), errors({ lookupAlbumInfo: false, catalogs: [] })])
      .toEqual([[], ['archive_albums'], ['archive_albums'], []]);
  });

  it('persists a rule and its independent defaults for a one-time tagging request without enabling automation', () => {
    const form = { ...createSourceForm(), directory: 'Inbox', includeExisting: true };
    expect(toSourceConfig(form, tagging)).toEqual({
      directory: 'Inbox',
      watch: false,
      watch_quiet_seconds: 10,
      grace_seconds: 300,
      actions: [{ action: { kind: 'tag', tagging }, enabled: true, on_discovery: false, scope: 'incremental', schedules: [] }],
    });
  });

  it('checks the watch quiet period only while watching and saves it with the folder', () => {
    const form = { ...createSourceForm(), directory: 'Inbox' };
    form.watchQuietSeconds = '';
    expect(getSourceFormErrors(form, tagging, []).quiet).toBe(false);

    form.watch = true;
    expect(getSourceFormErrors(form, tagging, []).quiet).toBe(true);
    expect(() => toSourceConfig(form)).toThrow('Invalid watch quiet period');
    form.watchQuietSeconds = 0;
    expect(getSourceFormErrors(form, tagging, []).quiet).toBe(true);

    form.watchQuietSeconds = 25;
    expect(getSourceFormErrors(form, tagging, []).quiet).toBe(false);
    expect(toSourceConfig(form)).toMatchObject({ watch: true, watch_quiet_seconds: 25 });
  });

  it('flags repeated schedule slots, invalid grace, incomplete actions and unavailable sources', () => {
    const form = createSourceForm();
    form.graceSeconds = '';
    form.rules.scan = { ...form.rules.scan, schedules: schedules.map(({ time }, id) => ({ id, time, timezone: '' })) };
    form.rules.tag = { ...form.rules.tag, onDiscovery: true };
    form.rules.archive_tracks = { ...form.rules.archive_tracks, onDiscovery: true };
    form.archive = { ...form.archive, layout: 'custom', customFolders: '' };
    form.rules.find_duplicates = {
      ...form.rules.find_duplicates,
      schedules: [{ id: 0, ...schedules[0]! }, { id: 1, ...schedules[0]! }],
    };

    expect(getSourceFormErrors(form, tagging, ['musicbrainz'])).toEqual({
      grace: true,
      quiet: false,
      actions: ['scan', 'tag', 'archive_tracks', 'find_duplicates'],
    });
  });
});

describe('folder scope', () => {
  const root = makeSource({ directory: '' }, 'root');
  const parent = makeSource({ directory: 'Music' }, 'parent');
  const child = makeSource({ directory: 'Music/Jazz' }, 'child');
  const grandchild = makeSource({ directory: 'Music/Jazz/Live' }, 'grandchild');
  const unrelated = makeSource({ directory: 'Music Boxes' }, 'unrelated');
  const sources = [grandchild, unrelated, root, child, parent];

  it('uses the closest fixed configuration and does not match similar string prefixes', () => {
    expect(folderScope('Music/Jazz/Live', sources)).toEqual({ parent: child, children: [] });
    expect(folderScope('Music', sources)).toEqual({ parent: root, children: [child, grandchild] });
    expect(folderScope('Music Boxes', sources)).toEqual({ parent: root, children: [] });
  });
});
