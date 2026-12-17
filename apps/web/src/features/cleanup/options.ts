import type { CleanupCategory, CleanupOptions, CleanupReason, CleanupStatus } from '../../api/cleanup';

export const CLEANUP_CATEGORIES = [
  'empty_directory',
  'invalid_symlink',
  'temporary_artifact',
  'orphan_lyrics',
  'orphan_album_attachments',
  'system_clutter',
  'empty_sidecar_lyrics',
  'empty_embedded_lyrics',
] as const satisfies readonly CleanupCategory[];

export const CLEANUP_STATUSES = [
  'pending', 'needs_confirmation', 'scan_issue', 'cleaned_automatically', 'cleaned_manually', 'invalidated', 'failed',
] as const satisfies readonly CleanupStatus[];

export const CLEANUP_REASONS = [
  'grace_period', 'missing', 'changed', 'associated', 'link_restored', 'link_unverifiable', 'link_parent_missing',
  'new_contents', 'protected', 'dependency_blocked', 'busy', 'io', 'interrupted',
] as const satisfies readonly CleanupReason[];

export function cleanupCategories(saved?: readonly CleanupCategory[] | null): CleanupCategory[] {
  return CLEANUP_CATEGORIES.filter((category) => saved == null || saved.includes(category));
}

export interface CleanupForm {
  categories: CleanupCategory[];
  autoClean: CleanupCategory[];
  forceInvalidSymlinks: boolean;
}

export function newCleanupForm(saved?: CleanupOptions): CleanupForm {
  return {
    categories: cleanupCategories(saved?.categories),
    autoClean: saved?.auto_clean ?? [],
    forceInvalidSymlinks: saved?.force_invalid_symlinks ?? false,
  };
}

export function cleanupOptions(form: CleanupForm): CleanupOptions {
  return {
    categories: form.categories,
    ...(form.autoClean.length > 0 ? { auto_clean: form.autoClean } : {}),
    ...(form.forceInvalidSymlinks ? { force_invalid_symlinks: true } : {}),
  };
}
