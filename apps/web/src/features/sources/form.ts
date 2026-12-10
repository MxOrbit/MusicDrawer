import type { RenameOptions, Source, SourceAction, SourceActionKind, SourceConfig, SourceSchedule, TaggingOptions } from '../../api/types';
import {
  DEFAULT_GROUP_ALBUMS_FORM,
  isGroupAlbumsFormValid,
  toGroupAlbumsForm,
  toGroupAlbumsOptions,
  type GroupAlbumsForm,
} from '../albums/options';
import {
  DEFAULT_ARCHIVE_ALBUMS_FORM,
  isArchiveAlbumsFormValid,
  toArchiveAlbumsForm,
  toArchiveAlbumsOptions,
  type ArchiveAlbumsForm,
} from '../albumArchive/options';
import { DEFAULT_ARCHIVE_FORM, isArchiveFormValid, toArchiveForm, toArchiveOptions, type ArchiveForm } from '../archive/options';
import { DEFAULT_RENAME_OPTIONS, validateTemplate } from '../organization/templates';
import { DEFAULT_TAGGING_OPTIONS, normalizeTagging } from '../tagging/options';

export const SOURCE_ACTION_KINDS: readonly SourceActionKind[] = ['scan', 'tag', 'rename', 'archive_tracks', 'group_albums', 'archive_albums'];

export const DEFAULT_SCHEDULE_TIME = '03:00';

const TIME_PATTERN = /^([01]\d|2[0-3]):[0-5]\d$/;

/** The source form as the user edits it. Settings of every action stay in the form so switching actions loses nothing. */
export interface SourceForm {
  /** Root-relative folder. Null until the user chooses one. */
  directory: string | null;
  watch: boolean;
  scheduleEnabled: boolean;
  /** True when the saved source already has a schedule, which turning it off must keep as a disabled schedule. */
  hadSchedule: boolean;
  time: string;
  timezone: string;
  kind: SourceActionKind;
  tagging: TaggingOptions;
  rename: RenameOptions;
  archive: ArchiveForm;
  groupAlbums: GroupAlbumsForm;
  archiveAlbums: ArchiveAlbumsForm;
}

export function browserTimezone(): string {
  return new Intl.DateTimeFormat().resolvedOptions().timeZone;
}

/** A new source watches nothing and has no schedule. */
export function createSourceForm(timezone: string): SourceForm {
  return {
    directory: null,
    watch: false,
    scheduleEnabled: false,
    hadSchedule: false,
    time: DEFAULT_SCHEDULE_TIME,
    timezone,
    kind: 'scan',
    tagging: DEFAULT_TAGGING_OPTIONS,
    rename: DEFAULT_RENAME_OPTIONS,
    archive: DEFAULT_ARCHIVE_FORM,
    groupAlbums: DEFAULT_GROUP_ALBUMS_FORM,
    archiveAlbums: DEFAULT_ARCHIVE_ALBUMS_FORM,
  };
}

/** A saved source config with every field the server may omit filled in with the server default. */
export interface ResolvedSourceConfig {
  directory: string;
  watch: boolean;
  schedule: (SourceSchedule & { timezone: string }) | null;
  action: SourceAction;
}

export function resolveSourceConfig(config: SourceConfig): ResolvedSourceConfig {
  return {
    directory: config.directory,
    watch: config.watch ?? false,
    schedule: config.schedule ? { ...config.schedule, timezone: config.schedule.timezone ?? 'UTC' } : null,
    action: config.action ?? { kind: 'scan' },
  };
}

export function sourceToForm(source: Source, fallbackTimezone: string): SourceForm {
  const { directory, watch, schedule, action } = resolveSourceConfig(source.config);
  const form = createSourceForm(fallbackTimezone);
  return {
    ...form,
    directory,
    watch,
    scheduleEnabled: schedule?.enabled ?? false,
    hadSchedule: schedule !== null,
    time: schedule?.time ?? form.time,
    timezone: schedule?.timezone ?? form.timezone,
    kind: action.kind,
    tagging: action.kind === 'tag' ? normalizeTagging(action.tagging) : form.tagging,
    rename: action.kind === 'rename' ? action.options : form.rename,
    archive: action.kind === 'archive_tracks' ? toArchiveForm(action.archive) : form.archive,
    groupAlbums: action.kind === 'group_albums' ? toGroupAlbumsForm(action.group_albums) : form.groupAlbums,
    archiveAlbums: action.kind === 'archive_albums' ? toArchiveAlbumsForm(action.archive_albums) : form.archiveAlbums,
  };
}

export interface SourceFormErrors {
  directory: boolean;
  time: boolean;
  timezone: boolean;
  action: boolean;
}

function hasSchedule(form: SourceForm): boolean {
  return form.scheduleEnabled || form.hadSchedule;
}

function isActionValid(form: SourceForm): boolean {
  switch (form.kind) {
    case 'scan':
    case 'tag':
      return true;
    case 'rename':
      return validateTemplate(form.rename.album_template) === null && validateTemplate(form.rename.loose_template) === null;
    case 'archive_tracks':
      return isArchiveFormValid(form.archive);
    case 'group_albums':
      return isGroupAlbumsFormValid(form.groupAlbums);
    case 'archive_albums':
      return isArchiveAlbumsFormValid(form.archiveAlbums);
  }
}

export function getSourceFormErrors(form: SourceForm): SourceFormErrors {
  return {
    directory: form.directory === null,
    time: hasSchedule(form) && !TIME_PATTERN.test(form.time),
    timezone: hasSchedule(form) && form.timezone === '',
    action: !isActionValid(form),
  };
}

export function isSourceFormValid(form: SourceForm): boolean {
  const errors = getSourceFormErrors(form);
  return !errors.directory && !errors.time && !errors.timezone && !errors.action;
}

/** Converts a valid form to the API config. Only the settings of the chosen action are sent. */
export function toSourceConfig(form: SourceForm & { directory: string }): SourceConfig {
  const schedule = hasSchedule(form)
    ? { enabled: form.scheduleEnabled, time: form.time, timezone: form.timezone }
    : null;
  const base = { directory: form.directory, watch: form.watch, schedule };
  switch (form.kind) {
    case 'scan':
      return { ...base, action: { kind: 'scan' } };
    case 'tag':
      return { ...base, action: { kind: 'tag', tagging: form.tagging } };
    case 'rename':
      return { ...base, action: { kind: 'rename', options: form.rename } };
    case 'archive_tracks': {
      const { destination } = form.archive;
      if (destination === null) {
        throw new Error('An archive source needs a destination');
      }
      return { ...base, action: { kind: 'archive_tracks', archive: toArchiveOptions({ ...form.archive, destination }) } };
    }
    case 'group_albums': {
      const { destination } = form.groupAlbums;
      if (destination === null) {
        throw new Error('A group-into-albums source needs a destination');
      }
      return {
        ...base,
        action: { kind: 'group_albums', group_albums: toGroupAlbumsOptions({ ...form.groupAlbums, destination }) },
      };
    }
    case 'archive_albums': {
      const { destination } = form.archiveAlbums;
      if (destination === null) {
        throw new Error('An archive-albums source needs a destination');
      }
      return {
        ...base,
        action: { kind: 'archive_albums', archive_albums: toArchiveAlbumsOptions({ ...form.archiveAlbums, destination }) },
      };
    }
  }
}

/** Lists the IANA time zones this browser knows, always including `current`. */
export function timezoneOptions(current: string): string[] {
  const known = new Set(Intl.supportedValuesOf('timeZone'));
  known.add('UTC');
  known.add(current);
  return [...known].sort((left, right) => left.localeCompare(right));
}
