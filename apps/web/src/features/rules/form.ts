import type { Catalog } from '../../api/refinement';
import type { RuleConfig } from '../../api/types';
import { cleanupOptions, isCleanupValid, newCleanupForm, type CleanupForm } from '../cleanup/options';
import {
  defaultMusicArchiveForm, isMusicArchiveFormValid, needsCatalogs, toMusicArchiveForm,
  toMusicArchiveOptions, type MusicArchiveForm,
} from '../musicArchive/options';
import { defaultTaggingOptions, isTaggingValid, normalizeTagging, type TaggingOptions } from '../tagging/options';

export const ruleKinds = ['tag', 'archive_music', 'cleanup_scan'] as const satisfies readonly RuleConfig['kind'][];

export type RuleForm =
  | { kind: 'tag'; value: TaggingOptions | null }
  | { kind: 'archive_music'; value: MusicArchiveForm }
  | { kind: 'cleanup_scan'; value: CleanupForm };

export function newRuleForm(kind: RuleConfig['kind'], config?: RuleConfig): RuleForm {
  switch (kind) {
    case 'tag':
      return { kind, value: config?.kind === kind ? normalizeTagging(config.tagging) : null };
    case 'archive_music':
      return { kind, value: config?.kind === kind ? toMusicArchiveForm(config.archive_music) : defaultMusicArchiveForm() };
    case 'cleanup_scan':
      return { kind, value: newCleanupForm(config?.kind === kind ? config.cleanup_scan : undefined) };
  }
}

export function taggingValues(value: TaggingOptions | null, catalogs?: readonly Catalog[]) {
  return value ?? defaultTaggingOptions(catalogs);
}

export function ruleConfig(form: RuleForm, catalogs?: readonly Catalog[], directory?: string): RuleConfig | null {
  switch (form.kind) {
    case 'tag': {
      const tagging = taggingValues(form.value, catalogs);
      return catalogs && isTaggingValid(tagging, catalogs) ? { kind: form.kind, tagging } : null;
    }
    case 'archive_music': {
      if ((needsCatalogs(form.value) && !catalogs) || !isMusicArchiveFormValid(form.value, catalogs, directory)) return null;
      const { albums, tracks, update_cue } = toMusicArchiveOptions(form.value, catalogs);
      return { kind: form.kind, archive_music: { albums, tracks, update_cue } };
    }
    case 'cleanup_scan':
      return isCleanupValid(form.value) ? { kind: form.kind, cleanup_scan: cleanupOptions(form.value) } : null;
  }
}

export function isRuleNameValid(name: string) {
  return name.length > 0 && Array.from(name).length <= 128 && !/\p{Cc}/u.test(name);
}
