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

/** Reads skipped for a stale or continuously busy file can be retried on demand. */
export function canRescanResult(result: FileResult): boolean {
  const reason = result.reason ?? '';
  if (result.status === 'failed') return CONFLICT_REASONS.includes(reason);
  return result.status === 'skipped' && (reason === 'source_file_changed' || reason === 'file_busy_timeout');
}
