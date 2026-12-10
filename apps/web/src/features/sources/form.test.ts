import { describe, expect, it } from 'vitest';
import { makeSource } from '../../test/fakeApi';
import { DEFAULT_GROUP_ALBUMS_FORM } from '../albums/options';
import { DEFAULT_ARCHIVE_ALBUMS_FORM } from '../albumArchive/options';
import { DEFAULT_ARCHIVE_FORM } from '../archive/options';
import { createSourceForm, getSourceFormErrors, isSourceFormValid, resolveSourceConfig, sourceToForm, toSourceConfig } from './form';

const TIMEZONE = 'Asia/Shanghai';

describe('source form', () => {
  it('starts without a watch or a schedule and runs a scan', () => {
    const form = createSourceForm(TIMEZONE);
    expect(isSourceFormValid(form)).toBe(false);
    expect(getSourceFormErrors(form).directory).toBe(true);
    expect(toSourceConfig({ ...form, directory: 'Inbox' })).toEqual({
      directory: 'Inbox',
      watch: false,
      schedule: null,
      action: { kind: 'scan' },
    });
  });

  it('sends a schedule only when one is enabled and keeps a saved one when it is turned off', () => {
    const form = { ...createSourceForm(TIMEZONE), directory: 'Inbox', time: '04:30' };
    expect(toSourceConfig({ ...form, scheduleEnabled: true })).toMatchObject({
      schedule: { enabled: true, time: '04:30', timezone: TIMEZONE },
    });

    const saved = sourceToForm(
      makeSource({ schedule: { enabled: true, time: '01:15', timezone: 'Europe/Paris' } }),
      TIMEZONE,
    );
    expect(toSourceConfig({ ...saved, directory: 'Inbox', scheduleEnabled: false }).schedule).toEqual({
      enabled: false,
      time: '01:15',
      timezone: 'Europe/Paris',
    });
  });

  it('sends only the settings of the chosen action', () => {
    const form = { ...createSourceForm(TIMEZONE), directory: '', kind: 'tag' as const };
    const config = toSourceConfig({ ...form, tagging: { match_mode: 'relaxed', overwrite: true } });
    expect(config.action).toEqual({ kind: 'tag', tagging: { match_mode: 'relaxed', overwrite: true } });
  });

  it('round-trips every action through the form', () => {
    const configs = [
      makeSource({ action: { kind: 'scan' } }).config,
      makeSource({ watch: true, action: { kind: 'tag', tagging: { match_mode: 'relaxed', overwrite: false } } }).config,
      makeSource({ action: { kind: 'rename', options: { album_template: '{title}', loose_template: '{artist}' } } }).config,
      makeSource({
        schedule: { enabled: true, time: '23:59', timezone: 'UTC' },
        action: {
          kind: 'archive_tracks',
          archive: { destination: 'Shelf', directory_template: '{artist}/{album}', filename_template: '{title}', include_album_tracks: true },
        },
      }).config,
      makeSource({
        action: {
          kind: 'group_albums',
          group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: 'Best Of' },
        },
      }).config,
      makeSource({
        action: { kind: 'group_albums', group_albums: { destination: '', link_other_releases: true, additional_directory: '' } },
      }).config,
      makeSource({
        action: { kind: 'archive_albums', archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}' } },
      }).config,
      makeSource({
        action: { kind: 'archive_albums', archive_albums: { destination: '', directory_template: '{album} [{date}]' } },
      }).config,
      makeSource({
        action: { kind: 'group_albums', group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: null } },
      }).config,
    ];
    for (const config of configs) {
      const form = sourceToForm({ id: 'source-1', revision: 1, config }, TIMEZONE);
      expect(toSourceConfig({ ...form, directory: config.directory })).toEqual(config);
    }
  });

  it('flags a bad time, a missing time zone and an invalid action only when they matter', () => {
    const base = { ...createSourceForm(TIMEZONE), directory: 'Inbox', time: '25:00', timezone: '' };
    expect(isSourceFormValid(base)).toBe(true);
    expect(getSourceFormErrors({ ...base, scheduleEnabled: true })).toMatchObject({ time: true, timezone: true });
    expect(getSourceFormErrors({ ...base, kind: 'rename', rename: { album_template: 'plain', loose_template: '{title}' } }).action).toBe(true);
    expect(getSourceFormErrors({ ...base, kind: 'archive_tracks', archive: DEFAULT_ARCHIVE_FORM }).action).toBe(true);
    expect(getSourceFormErrors({ ...base, kind: 'group_albums', groupAlbums: DEFAULT_GROUP_ALBUMS_FORM }).action).toBe(true);
    expect(getSourceFormErrors({ ...base, kind: 'archive_albums', archiveAlbums: DEFAULT_ARCHIVE_ALBUMS_FORM }).action).toBe(true);
  });

  it('fills in the server defaults for fields a saved config omits', () => {
    expect(resolveSourceConfig({ directory: 'Inbox', schedule: { enabled: true, time: '05:00' } })).toEqual({
      directory: 'Inbox',
      watch: false,
      schedule: { enabled: true, time: '05:00', timezone: 'UTC' },
      action: { kind: 'scan' },
    });
  });
});
