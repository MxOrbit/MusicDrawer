import { describe, expect, it } from 'vitest';
import type { Catalog } from '../../api/refinement';
import type { ArchiveAlbumsOptions, SourceAction } from '../../api/types';
import { makeSource } from '../../test/fakeApi';
import { defaultTaggingOptions } from '../tagging/options';
import {
  createSourceForm,
  getSourceFormErrors,
  needsSourceList,
  sourceActionKinds,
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
    form.rules.archive_music = { ...form.rules.archive_music, enabled: false };
    form.rules.tag = { ...form.rules.tag, enabled: false };
    expect(getSourceFormErrors(form, tagging, [])).toEqual({ grace: false, quiet: false, actions: [] });
    const config = toSourceConfig({ ...form, directory: 'Inbox' });
    expect(config.actions).toEqual([]);
    expect(config.disabled_unconfigured_actions).toEqual(['tag', 'archive_music']);
    const reopened = sourceToForm(makeSource(config));
    expect(reopened.rules.archive_music.enabled).toBe(false);
    expect(reopened.rules.scan.enabled).toBe(true);
    reopened.rules.tag = { ...reopened.rules.tag, enabled: true };
    expect(toSourceConfig({ ...reopened, directory: 'Inbox' }).disabled_unconfigured_actions).toEqual(['archive_music']);
  });

  it.each(['link', 'copy'] as const)('keeps exact saved %s settings and schedules when adding Archive music', (release_mode) => {
    const legacy = {
      action: { kind: 'group_albums' as const, group_albums: { destination: 'Shelf', release_mode, additional_directory: release_mode === 'link' ? 'Extras' : null } },
      enabled: true,
      schedules: [{ time: '04:30' }, { time: '07:00', timezone: 'Asia/Shanghai' }],
      on_discovery: true,
      scope: 'whole_directory' as const,
    };
    const fixture = makeSource({ directory: 'Inbox' });
    const source = { ...fixture, config: { ...fixture.config, actions: [legacy], disabled_unconfigured_actions: ['tag' as const] } };
    expect(sourceActionKinds(source.config.actions)).toEqual(['scan', 'tag', 'archive_music', 'group_albums']);
    const form = sourceToForm(source);
    form.rules.archive_music = { ...form.rules.archive_music, editedOptions: true, schedules: [{ id: 0, time: '10:00', timezone: 'UTC' }] };
    form.musicArchive.albums.lookup = false;
    const config = toSourceConfig(form);
    expect(config.disabled_unconfigured_actions).toEqual(['tag']);
    expect(config.actions?.[0]).toEqual(legacy);
    expect(config.actions?.[1]).toMatchObject({
      action: { kind: 'archive_music', archive_music: { albums: { lookup_release_date: false }, tracks: { include_album_tracks: false } } },
      schedules: [{ time: '10:00', timezone: 'UTC' }],
    });
    const reopened = sourceToForm({ ...source, config });
    expect(toSourceConfig(reopened)).toEqual(config);

    reopened.rules.group_albums.enabled = false;
    expect(toSourceConfig(reopened).actions?.[0]).toEqual({ ...legacy, enabled: false });
  });

  it('round-trips action options and separate schedules, including retained disabled rules', () => {
    const actions: SourceAction[] = [
      { kind: 'scan' },
      { kind: 'tag', tagging: { ...tagging, catalogs: ['discogs', 'musicbrainz'], fields: ['lyrics', 'artwork'] } },
      { kind: 'archive_music', archive_music: { mode: 'full', albums: null, tracks: { destination: 'Shelf', filename_template: '{title}', include_album_tracks: true } } },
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
        enabled: action.kind !== 'archive_music',
        on_discovery: action.kind === 'tag' || action.kind === 'archive_music',
        ...(action.kind === 'archive_music' ? {} : { scope: action.kind === 'tag' ? 'whole_directory' as const : 'incremental' as const }),
        schedules: action.kind === 'tag' || action.kind === 'archive_music' ? schedules : [],
      })),
    });
    const form = sourceToForm(source);
    const config = toSourceConfig(form);
    expect(config).toEqual(source.config);
    expect(form.includeExisting).toBe(false);
  });

  it('uses the saved archive mode for schedules and manual runs independently of discovery and generic scope', () => {
    const source = makeSource({ directory: 'Inbox', actions: [{
      action: { kind: 'archive_music', archive_music: {
        mode: 'scan', include_target_extras: true, albums: null, tracks: { destination: 'Inbox/Singles' },
      } },
      enabled: true, schedules, on_discovery: true, scope: 'whole_directory',
    }] });
    const form = sourceToForm(source);
    expect(form.musicArchive).toMatchObject({ mode: 'scan', includeTargetExtras: true });
    const rule = toSourceConfig(form).actions?.[0];
    expect(rule).toMatchObject({
      action: { archive_music: { mode: 'scan', include_target_extras: true } },
      schedules, on_discovery: true,
    });
    expect(rule).not.toHaveProperty('scope');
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
    form.rules.archive_music = { ...form.rules.archive_music, editedOptions: true };
    expect(toSourceConfig({ ...form, directory: 'Inbox' }, tagging, available).actions?.[0]?.action).toMatchObject({
      archive_music: { albums: { lookup_release_date: true, catalogs: ['musicbrainz', 'discogs'] } },
    });
    expect(needsSourceList(form)).toBe(true);
    const errors = (albums: Partial<typeof form.musicArchive.albums>) =>
      getSourceFormErrors({ ...form, musicArchive: { ...form.musicArchive, albums: { ...form.musicArchive.albums, ...albums } } }, tagging, ['musicbrainz']).actions;
    expect([errors({}), errors({ catalogs: [] }), errors({ catalogs: ['kugou'] }), errors({ lookup: false, catalogs: [] })])
      .toEqual([[], ['archive_music'], ['archive_music'], []]);
  });

  it('preserves an unavailable legacy catalog on unrelated edits but checks it when action options change', () => {
    const source = makeSource({ actions: [{
      action: { kind: 'archive_albums', archive_albums: {
        destination: 'Shelf', directory_template: '{album_artist}/{album}', lookup_release_date: true, catalogs: ['discogs'],
      } },
      enabled: true,
      schedules: [{ time: '04:30', timezone: 'UTC' }],
    }] });
    const form = sourceToForm(source);
    form.graceSeconds = 60;
    form.rules.archive_albums.enabled = false;
    expect(needsSourceList(form)).toBe(false);
    expect(getSourceFormErrors(form, tagging, ['musicbrainz']).actions).toEqual([]);
    expect(toSourceConfig(form)).toMatchObject({ grace_seconds: 60, actions: [{ ...source.config.actions![0], enabled: false }] });

    form.archiveAlbums.updateCue = false;
    form.rules.archive_albums.editedOptions = true;
    expect(needsSourceList(form)).toBe(true);
    expect(getSourceFormErrors(form, tagging, ['musicbrainz']).actions).toEqual(['archive_albums']);
    expect(getSourceFormErrors(form, tagging, ['musicbrainz', 'discogs']).actions).toEqual([]);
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
    form.rules.archive_music = { ...form.rules.archive_music, onDiscovery: true };
    form.musicArchive.tracks = { ...form.musicArchive.tracks, layout: 'custom', customFolder: '' };

    expect(getSourceFormErrors(form, tagging, ['musicbrainz'])).toEqual({
      grace: true,
      quiet: false,
      actions: ['scan', 'tag', 'archive_music'],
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
