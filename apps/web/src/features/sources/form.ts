import type { Catalog } from '../../api/refinement';
import type { Source, SourceAction, SourceActionKind, SourceConfig } from '../../api/types';
import {
  archiveScopeOptions,
  defaultMusicArchiveForm,
  isMusicArchiveFormValid,
  needsCatalogs,
  toMusicArchiveForm,
  toMusicArchiveOptions,
  type MusicArchiveForm,
} from '../musicArchive/options';
import { defaultTaggingOptions, isTaggingValid, normalizeTagging, type TaggingOptions } from '../tagging/options';

type ApiSourceRule = NonNullable<SourceConfig['actions']>[number];
type SourceRule = ApiSourceRule & { action: SourceAction };
type ScheduleScope = NonNullable<SourceRule['scope']>;
export const SOURCE_ACTION_KINDS = ['scan', 'tag', 'archive_music'] as const satisfies readonly SourceActionKind[];
export type EditableSourceAction = (typeof SOURCE_ACTION_KINDS)[number];

export function isEditableSourceAction(kind: string): kind is EditableSourceAction {
  return SOURCE_ACTION_KINDS.some((candidate) => candidate === kind);
}

function isCurrentSourceRule(rule: ApiSourceRule): rule is SourceRule {
  return rule.action.kind === 'find_duplicates' || isEditableSourceAction(rule.action.kind);
}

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
  editedOptions: boolean;
  enabled: boolean;
  schedules: ScheduleForm[];
  onDiscovery: boolean;
  scope: ScheduleScope;
}

export interface SourceForm {
  directory: string;
  watch: boolean;
  watchQuietSeconds: number | string;
  graceSeconds: number | string;
  rules: Record<EditableSourceAction, RuleForm>;
  tagging: TaggingOptions | null;
  musicArchive: MusicArchiveForm;
  savedRules: readonly SourceRule[];
  duplicatesDisabled: boolean;
  includeExisting: boolean;
}

export function supportsDiscovery(kind: EditableSourceAction): boolean {
  return kind !== 'scan';
}

export function isActionEnabled(config: SourceConfig, kind: SourceActionKind): boolean {
  return config.actions?.find(({ action }) => action.kind === kind)?.enabled
    ?? !config.disabled_unconfigured_actions?.includes(kind);
}

export function createSourceForm(): SourceForm {
  const rule: RuleForm = { editedOptions: false, enabled: true, schedules: [], onDiscovery: false, scope: 'incremental' };
  return {
    directory: '',
    watch: false,
    watchQuietSeconds: DEFAULT_WATCH_QUIET_SECONDS,
    graceSeconds: DEFAULT_GRACE_SECONDS,
    rules: {
      scan: rule,
      tag: rule,
      archive_music: rule,
    },
    tagging: null,
    musicArchive: defaultMusicArchiveForm(),
    savedRules: [],
    duplicatesDisabled: false,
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
  form.savedRules = (actions ?? []).filter(isCurrentSourceRule);
  form.duplicatesDisabled = source.config.disabled_unconfigured_actions?.includes('find_duplicates') ?? false;
  for (const kind of SOURCE_ACTION_KINDS) {
    form.rules[kind] = { ...form.rules[kind], enabled: isActionEnabled(source.config, kind) };
  }
  for (const rule of form.savedRules) {
    const { action } = rule;
    if (action.kind === 'find_duplicates') continue;
    form.rules[action.kind] = {
      ...form.rules[action.kind],
      schedules: (rule.schedules ?? []).map(({ time, timezone }, id) => ({ id, time, timezone: timezone ?? 'UTC' })),
      onDiscovery: rule.on_discovery ?? false,
      scope: action.kind === 'archive_music' ? 'incremental' : rule.scope ?? form.rules[action.kind].scope,
    };
    switch (action.kind) {
      case 'scan': break;
      case 'tag': form.tagging = normalizeTagging(action.tagging); break;
      case 'archive_music': form.musicArchive = toMusicArchiveForm(action.archive_music); break;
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

export function hasRule(form: SourceForm, kind: EditableSourceAction): boolean {
  const rule = form.rules[kind];
  return form.savedRules.some(({ action }) => action.kind === kind)
    || rule.editedOptions || rule.schedules.length > 0 || rule.onDiscovery
    || (kind === 'tag' && (rule.scope !== 'incremental' || form.includeExisting));
}

/** Whether saving must wait until the sources that are set up are known, because a rule chooses among them. */
export function needsSourceList(form: SourceForm): boolean {
  return hasRule(form, 'tag')
    || (hasRule(form, 'archive_music') && needsCatalogs(form.musicArchive));
}

function optionsValid(form: SourceForm, kind: EditableSourceAction, tagging: TaggingOptions, available?: readonly Catalog[]): boolean {
  switch (kind) {
    case 'scan': return true;
    case 'tag': return isTaggingValid(tagging, available);
    case 'archive_music': return isMusicArchiveFormValid(form.musicArchive, available, form.directory);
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

function toAction(form: SourceForm, kind: EditableSourceAction, tagging: TaggingOptions, available?: readonly Catalog[]): SourceAction {
  switch (kind) {
    case 'scan': return { kind };
    case 'tag': return { kind, tagging };
    case 'archive_music': return { kind, archive_music: toMusicArchiveOptions(form.musicArchive, available, form.directory) };
  }
}

export function toSourceConfig(form: SourceForm, tagging = form.tagging ?? defaultTaggingOptions(), available?: readonly Catalog[]): SourceConfig {
  if (!isGraceValid(form.graceSeconds)) throw new Error('Invalid write grace period');
  const quietSeconds = isQuietValid(form.watchQuietSeconds) ? form.watchQuietSeconds : DEFAULT_WATCH_QUIET_SECONDS;
  if (form.watch && !isQuietValid(form.watchQuietSeconds)) throw new Error('Invalid watch quiet period');
  const disabledUnconfigured: SourceActionKind[] = SOURCE_ACTION_KINDS.filter((kind) => !form.rules[kind].enabled && !hasRule(form, kind));
  if (form.duplicatesDisabled) disabledUnconfigured.push('find_duplicates');
  function serializeRule(kind: EditableSourceAction, saved?: SourceRule): SourceRule {
    const rule = form.rules[kind];
    const schedules = rule.schedules.map(({ id, time, timezone }) => {
      const previous = saved?.schedules?.[id];
      if (previous?.time === time && (previous.timezone ?? 'UTC') === timezone) return previous;
      return { time, timezone };
    });
    const onDiscovery = supportsDiscovery(kind) && rule.onDiscovery;
    const { scope: savedScope, ...savedRule } = saved ?? {};
    let action = saved && !rule.editedOptions ? saved.action : toAction(form, kind, tagging, available);
    if (action.kind === 'archive_music' && saved && !rule.editedOptions) {
      const { mode: _mode, include_target_extras: _extras, ...options } = action.archive_music;
      action = { ...action, archive_music: { ...options, ...archiveScopeOptions(form.musicArchive, form.directory) } };
    }
    return {
      ...savedRule,
      action,
      enabled: rule.enabled,
      ...(saved === undefined || saved.schedules !== undefined || schedules.length > 0 ? { schedules } : {}),
      ...(saved === undefined || onDiscovery !== (saved.on_discovery ?? false) ? { on_discovery: onDiscovery } : {}),
      ...(kind === 'archive_music' ? {} : { scope: saved && rule.scope === (savedScope ?? 'incremental') ? savedScope : rule.scope }),
    };
  }
  const actions = [
    ...form.savedRules.map((saved) => saved.action.kind === 'find_duplicates' ? saved : serializeRule(saved.action.kind, saved)),
    ...SOURCE_ACTION_KINDS.filter((kind) => hasRule(form, kind) && !form.savedRules.some(({ action }) => action.kind === kind))
      .map((kind) => serializeRule(kind)),
  ];
  return {
    directory: form.directory,
    watch: form.watch,
    watch_quiet_seconds: quietSeconds,
    grace_seconds: form.graceSeconds,
    ...(disabledUnconfigured.length > 0 && { disabled_unconfigured_actions: disabledUnconfigured }),
    actions,
  };
}

export function browserTimezone(): string {
  return new Intl.DateTimeFormat().resolvedOptions().timeZone;
}

export function timezoneOptions(current: readonly string[]): string[] {
  return [...new Set(['UTC', ...Intl.supportedValuesOf('timeZone'), ...current])].sort((left, right) => left.localeCompare(right));
}
