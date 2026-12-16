import type { PlanTrigger, SourceConfig } from '../../api/types';

export type FileTrigger = NonNullable<PlanTrigger['files']>;
type FileCondition = FileTrigger['groups'][number];
type FileEventKind = FileCondition['events'][number];
type FileCategory = NonNullable<FileCondition['categories']>[number];
type FileScope = NonNullable<FileTrigger['scope']>;
type QuietSettings = NonNullable<SourceConfig['quiet']>;

export const fileEventKinds = ['created', 'modified', 'moved', 'deleted'] as const satisfies readonly FileEventKind[];
export const fileCategories = ['music', 'track_attachment', 'album_image', 'album_attachment', 'directory', 'all_files'] as const satisfies readonly FileCategory[];
export const fileScopes = ['unit', 'folder', 'tree', 'source'] as const satisfies readonly FileScope[];
export const quietModes = ['source', 'folder', 'scope'] as const satisfies readonly QuietSettings['mode'][];
export const defaultQuiet: QuietSettings = { seconds: 10, mode: 'source', include_ignored: false };

export interface FileConditionDraft {
  key: number;
  events: FileEventKind[];
  categories: FileCategory[];
  include: string;
  paths: string;
}

export interface FileTriggerFields {
  groups: FileConditionDraft[];
  exclude: string;
  scope: FileScope;
  include_unmatched: boolean;
}

export function patternLines(text: string): string[] {
  return text.split(/\r?\n/).filter((line) => line.trim() !== '');
}

export function fileTriggerFields(files: FileTrigger): FileTriggerFields {
  return {
    groups: files.groups.map(({ events, categories = [], include = [], paths = [] }, key) => ({
      key, events, categories, include: include.join('\n'), paths: paths.join('\n'),
    })),
    exclude: files.exclude?.join('\n') ?? '',
    scope: files.scope ?? 'unit',
    include_unmatched: files.include_unmatched ?? true,
  };
}

export function fileTriggerValues(fields: FileTriggerFields): FileTrigger {
  return {
    ...fields,
    groups: fields.groups.map(({ events, categories, include, paths }) => ({
      events, categories, include: patternLines(include), paths: patternLines(paths),
    })),
    exclude: patternLines(fields.exclude),
  };
}

export function validFileTrigger(fields: FileTriggerFields): boolean {
  return fields.groups.length > 0 && fields.groups.every(({ events, categories, include }) =>
    events.length > 0 && (categories.length > 0 || include.trim() !== ''));
}
