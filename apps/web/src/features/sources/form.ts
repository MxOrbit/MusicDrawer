import type { Catalog } from '../../api/refinement';
import type { DuplicateOptions, RenameOptions, Source, SourceAction, SourceActionKind, SourceConfig } from '../../api/types';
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
import { defaultTaggingOptions, isTaggingValid, normalizeTagging, type TaggingOptions } from '../tagging/options';

type SourceRule = NonNullable<SourceConfig['actions']>[number];
type ScheduleScope = NonNullable<SourceRule['scope']>;

export const SOURCE_ACTION_KINDS: readonly SourceActionKind[] = [
  'scan', 'tag', 'rename', 'archive_tracks', 'group_albums', 'archive_albums', 'find_duplicates',
];

export const DEFAULT_GRACE_SECONDS = 300;
export const MAX_GRACE_SECONDS = 4_294_967_295;
export const DEFAULT_WATCH_QUIET_SECONDS = 10;
const TIME_PATTERN = /^([01]\d|2[0-3]):[0-5]\d$/;

export interface ScheduleForm {
  id: number;
  time: string;
  timezone: string;
}

interface RuleForm {
  saved: boolean;
  editedOptions: boolean;
  enabled: boolean;
  schedules: ScheduleForm[];
  onDiscovery: boolean;
  scope: ScheduleScope;
}

export interface SourceForm {
  directory: string | null;
  watch: boolean;
  watchQuietSeconds: number | string;
  graceSeconds: number | string;
  rules: Record<SourceActionKind, RuleForm>;
  tagging: TaggingOptions | null;
  rename: RenameOptions;
  archive: ArchiveForm;
  groupAlbums: GroupAlbumsForm;
  archiveAlbums: ArchiveAlbumsForm;
  duplicates: DuplicateOptions;
  includeExisting: boolean;
}

export function supportsDiscovery(kind: SourceActionKind): boolean {
  return kind !== 'scan' && kind !== 'find_duplicates';
}

export function isActionEnabled(config: SourceConfig, kind: SourceActionKind): boolean {
  return config.actions?.find(({ action }) => action.kind === kind)?.enabled
    ?? !config.disabled_unconfigured_actions?.includes(kind);
}

export function createSourceForm(): SourceForm {
  const rule: RuleForm = { saved: false, editedOptions: false, enabled: true, schedules: [], onDiscovery: false, scope: 'incremental' };
  return {
    directory: null,
    watch: false,
    watchQuietSeconds: DEFAULT_WATCH_QUIET_SECONDS,
    graceSeconds: DEFAULT_GRACE_SECONDS,
    rules: {
      scan: rule,
      tag: rule,
      rename: rule,
      archive_tracks: rule,
      group_albums: rule,
      archive_albums: rule,
      find_duplicates: rule,
    },
    tagging: null,
    rename: DEFAULT_RENAME_OPTIONS,
    archive: DEFAULT_ARCHIVE_FORM,
    groupAlbums: DEFAULT_GROUP_ALBUMS_FORM,
    archiveAlbums: DEFAULT_ARCHIVE_ALBUMS_FORM,
    duplicates: { include_weak: false },
    includeExisting: false,
  };
}

export function sourceToForm(source: Source): SourceForm {
  const { directory, watch, watch_quiet_seconds, grace_seconds, actions } = source.config;
  const form = createSourceForm();
  form.directory = directory;
  form.watch = watch ?? false;
  form.watchQuietSeconds = watch_quiet_seconds ?? DEFAULT_WATCH_QUIET_SECONDS;
  form.graceSeconds = grace_seconds ?? DEFAULT_GRACE_SECONDS;
  for (const kind of SOURCE_ACTION_KINDS) {
    form.rules[kind] = { ...form.rules[kind], enabled: isActionEnabled(source.config, kind) };
  }
  for (const rule of actions ?? []) {
    const { action } = rule;
    form.rules[action.kind] = {
      ...form.rules[action.kind],
      saved: true,
      schedules: (rule.schedules ?? []).map(({ time, timezone }, id) => ({ id, time, timezone: timezone ?? 'UTC' })),
      onDiscovery: rule.on_discovery ?? false,
      scope: rule.scope ?? form.rules[action.kind].scope,
    };
    switch (action.kind) {
      case 'scan': break;
      case 'tag': form.tagging = normalizeTagging(action.tagging); break;
      case 'rename': form.rename = action.options; break;
      case 'archive_tracks': form.archive = toArchiveForm(action.archive); break;
      case 'group_albums': form.groupAlbums = toGroupAlbumsForm(action.group_albums); break;
      case 'archive_albums': form.archiveAlbums = toArchiveAlbumsForm(action.archive_albums); break;
      case 'find_duplicates': form.duplicates = action.duplicates; break;
    }
  }
  return form;
}

export function scheduleHasValidTime(schedule: ScheduleForm): boolean {
  return TIME_PATTERN.test(schedule.time);
}

export function scheduleDuplicates(schedule: ScheduleForm, schedules: readonly ScheduleForm[]): boolean {
  return schedules.some(({ id, time, timezone }) => id !== schedule.id && time === schedule.time && timezone === schedule.timezone);
}

export function validScheduleCount(schedules: readonly ScheduleForm[]): number {
  return schedules.filter((slot) => scheduleHasValidTime(slot) && slot.timezone !== '' && !scheduleDuplicates(slot, schedules)).length;
}

function isQuietValid(value: SourceForm['watchQuietSeconds']): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= 1 && value <= MAX_GRACE_SECONDS;
}

function isGraceValid(value: SourceForm['graceSeconds']): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= 0 && value <= MAX_GRACE_SECONDS;
}

export function hasRule(form: SourceForm, kind: SourceActionKind): boolean {
  const rule = form.rules[kind];
  return rule.saved || rule.editedOptions || rule.schedules.length > 0 || rule.onDiscovery
    || (kind === 'tag' && (rule.scope !== 'incremental' || form.includeExisting));
}

function optionsValid(form: SourceForm, kind: SourceActionKind, tagging: TaggingOptions, available?: readonly Catalog[]): boolean {
  switch (kind) {
    case 'scan':
    case 'find_duplicates': return true;
    case 'tag': return isTaggingValid(tagging, available);
    case 'rename': return validateTemplate(form.rename.album_template) === null && validateTemplate(form.rename.loose_template) === null;
    case 'archive_tracks': return isArchiveFormValid(form.archive);
    case 'group_albums': return isGroupAlbumsFormValid(form.groupAlbums);
    case 'archive_albums': return isArchiveAlbumsFormValid(form.archiveAlbums);
  }
}

export function getSourceFormErrors(form: SourceForm, tagging: TaggingOptions, available?: readonly Catalog[]) {
  return {
    grace: !isGraceValid(form.graceSeconds),
    quiet: form.watch && !isQuietValid(form.watchQuietSeconds),
    actions: SOURCE_ACTION_KINDS.filter((kind) => {
      if (!hasRule(form, kind)) return false;
      const { schedules } = form.rules[kind];
      return !optionsValid(form, kind, tagging, available) || validScheduleCount(schedules) !== schedules.length;
    }),
  };
}

function toAction(form: SourceForm, kind: SourceActionKind, tagging: TaggingOptions): SourceAction {
  switch (kind) {
    case 'scan': return { kind };
    case 'tag': return { kind, tagging };
    case 'rename': return { kind, options: form.rename };
    case 'find_duplicates': return { kind, duplicates: form.duplicates };
    case 'archive_tracks': {
      const { destination } = form.archive;
      if (destination === null) throw new Error('An archive rule needs a destination');
      return { kind, archive: toArchiveOptions({ ...form.archive, destination }) };
    }
    case 'group_albums': {
      const { destination } = form.groupAlbums;
      if (destination === null) throw new Error('A group-albums rule needs a destination');
      return { kind, group_albums: toGroupAlbumsOptions({ ...form.groupAlbums, destination }) };
    }
    case 'archive_albums': {
      const { destination } = form.archiveAlbums;
      if (destination === null) throw new Error('An archive-albums rule needs a destination');
      return { kind, archive_albums: toArchiveAlbumsOptions({ ...form.archiveAlbums, destination }) };
    }
  }
}

export function toSourceConfig(form: SourceForm & { directory: string }, tagging = form.tagging ?? defaultTaggingOptions()): SourceConfig {
  if (!isGraceValid(form.graceSeconds)) throw new Error('Invalid write grace period');
  const quietSeconds = isQuietValid(form.watchQuietSeconds) ? form.watchQuietSeconds : DEFAULT_WATCH_QUIET_SECONDS;
  if (form.watch && !isQuietValid(form.watchQuietSeconds)) throw new Error('Invalid watch quiet period');
  const disabledUnconfigured = SOURCE_ACTION_KINDS.filter((kind) => !form.rules[kind].enabled && !hasRule(form, kind));
  return {
    directory: form.directory,
    watch: form.watch,
    watch_quiet_seconds: quietSeconds,
    grace_seconds: form.graceSeconds,
    ...(disabledUnconfigured.length > 0 && { disabled_unconfigured_actions: disabledUnconfigured }),
    actions: SOURCE_ACTION_KINDS.filter((kind) => hasRule(form, kind)).map((kind) => {
      const rule = form.rules[kind];
      return {
        action: toAction(form, kind, tagging),
        enabled: rule.enabled,
        schedules: rule.schedules.map(({ time, timezone }) => ({ time, timezone })),
        on_discovery: supportsDiscovery(kind) && rule.onDiscovery,
        scope: rule.scope,
      };
    }),
  };
}

export function browserTimezone(): string {
  return new Intl.DateTimeFormat().resolvedOptions().timeZone;
}

export function timezoneOptions(current: readonly string[]): string[] {
  return [...new Set(['UTC', ...Intl.supportedValuesOf('timeZone'), ...current])].sort((left, right) => left.localeCompare(right));
}
