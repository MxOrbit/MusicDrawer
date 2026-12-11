import type { FileResult } from '../../api/types';

/** Failures that mean the file changed under the job or that a move may be half done. */
const CONFLICT_REASONS = [
  'tag_conflict',
  'refinement_changed',
  'source_changed',
  'source_file_changed',
  'rename_conflict',
  'archive_conflict',
  'album_archive_conflict',
];

/**
 * Whether a result stopped because the file on disk no longer matches what the job planned for.
 * Only then is a fresh read of the file worth offering. The server also reports a stale input
 * as skipped with `source_file_changed`.
 */
export function isFileConflict(result: FileResult): boolean {
  const reason = result.reason ?? '';
  if (result.status === 'failed') return CONFLICT_REASONS.includes(reason);
  return result.status === 'skipped' && reason === 'source_file_changed';
}
