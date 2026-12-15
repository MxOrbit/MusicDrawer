import type { CleanupCategory, CleanupStatus } from '../../api/cleanup';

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

export const CLEANUP_STATUSES = ['pending', 'needs_confirmation', 'scan_issue'] as const satisfies readonly CleanupStatus[];

export function cleanupCategories(saved?: readonly CleanupCategory[] | null): CleanupCategory[] {
  return CLEANUP_CATEGORIES.filter((category) => saved == null || saved.includes(category));
}
