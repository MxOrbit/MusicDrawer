import type { TFunction } from 'i18next';
import type { ApiError } from '../../api/errors';
import { processedCount, type FileResult, type Job, type JobKind, type JobResult } from '../../api/types';

export function jobScopeLabel(t: TFunction, job: Job): string {
  if (job.selected_count != null) return t('actions.scope', { count: job.selected_count });
  return job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`;
}

/** Music archiving can also have a folder result for recovered attachments. */
export function progressLabel(t: TFunction, job: Job, compact: boolean): string {
  const count = processedCount(job);
  if (job.kind === 'tag' && count > 0) {
    return t('runSummary.tagged', { updated: job.updated, total: count });
  }
  if (job.kind === 'archive_music') {
    return t('detail.resultCount', { count });
  }
  return t(compact ? 'queue.processed' : 'detail.processedSoFar', { count });
}

export function runResultLabel(t: TFunction, result: JobResult, kind?: JobKind | ''): string {
  // A successful lookup can still end without a match or a write.
  if (kind === 'tag' && result === 'succeeded') return t('jobResult.noErrors');
  return result === 'succeeded' || result === 'failed' ? t(`jobResult.${result}`) : t(`jobStatus.${result}`);
}

/** For native selects and other status summaries that can only contain text. */
export function runStatusLabel(t: TFunction, { kind, state, result, reminders }: Pick<Job, 'kind' | 'state' | 'result' | 'reminders'>): string {
  const labels = [t(`jobStatus.${state}`)];
  if (result !== null) labels.push(runResultLabel(t, result, kind));
  if (reminders.needs_review > 0) labels.push(t('jobReminders.needsReview', { count: reminders.needs_review }));
  if (reminders.related_incomplete > 0) labels.push(t('jobReminders.relatedIncomplete', { count: reminders.related_incomplete }));
  return labels.join(' · ');
}

export function reasonLabel(t: TFunction, code: string): string {
  return t(`reasons.${code}`, { code, defaultValue: t('reasons.unknown', { code }) });
}

export function resultReasons(result: FileResult): string[] {
  const secondary = result.other_reasons ?? [];
  return [...new Set(result.reason ? [result.reason, ...secondary] : secondary)];
}

export function isAttachmentRecoveryResult(result: FileResult | null): boolean {
  return result?.reason === 'album_attachments_recovered' || result?.reason === 'album_attachment_failed';
}

export function tagFieldLabel(t: TFunction, field: string): string {
  return t(`tagFields.${field}`, { defaultValue: field });
}

export function selectedTagFieldLabel(t: TFunction, field: string): string {
  return field === 'artwork' ? t('tagging.artwork') : t([`refinement.fields.${field}`, `editorCommon.fields.${field}`], { defaultValue: field });
}

export function errorLabel(t: TFunction, error: ApiError): string {
  return error.code === null
    ? t('errors.http', { status: error.status })
    : t(`errors.${error.code}`, { defaultValue: t('errors.unknown', { code: error.code }) });
}

const SCAN_REASONS = ['read_failed', 'discovery_failed', 'source_file_changed'];

const DUPLICATE_REASONS = ['duplicate_deleted', 'fingerprint_unavailable_for_file', 'duplicate_link_skipped', 'file_busy', ...SCAN_REASONS];

const ARCHIVE_REASONS = [
  'album_assignment_ambiguous',
  'album_track_excluded',
  'non_album_track_excluded',
  'album_metadata_ambiguous',
  'album_dependency_cycle',
  'album_joined',
  'album_merged',
  'album_collision_kept',
  'album_partial',
  'album_disambiguated',
  'album_attachments_recovered',
  'album_attachment_failed',
  'album_link_conflict',
  'album_link_failed',
  'album_link_pending',
  'album_link_unsupported',
  'album_copy_conflict',
  'album_copy_failed',
  'album_archive_conflict',
  'archive_peer_changed',
  'archive_mapping_ambiguous',
  'archive_mapping_unverified',
  'archive_mapping_different',
  'archive_already_mapped',
  'archive_unknown_target',
  'automation_ignored',
  'archive_other_copy',
  'archive_copy_moved',
  'archive_copy_deleted',
  'archive_disposition_directory',
  'archive_units_combined',
  'archive_selection_changed',
  'archive_dependency_failed',
  'archive_fingerprint_unavailable',
  'directory_unavailable',
  'filename_preserved',
  'missing_tags',
  'destination_exists',
  'cross_device',
  'archive_conflict',
  'archive_incomplete',
  'archive_failed',
  'archive_unverified',
  'lyrics_conflict',
  'source_missing',
  'invalid_filename',
  'invalid_path',
  'not_regular_file',
  ...SCAN_REASONS,
];

const TAG_REASONS = [
  'lyrics_unverified',
  'insufficient_evidence',
  'no_match',
  'ambiguous_match',
  'provider_failed',
  'catalog_verification_required',
  'catalog_rate_limited',
  'tag_failed',
  'tag_unverified',
  'tag_conflict',
  'tag_hard_link',
  'tag_read_only',
  'tag_fs_unsupported',
  ...SCAN_REASONS,
];

const REFINE_REASONS = [
  'refinement_changed',
  'lyrics_no_match',
  'lyrics_lookup_failed',
  'tag_failed',
  'tag_unverified',
  'tag_conflict',
  'tag_hard_link',
  'tag_read_only',
  'tag_fs_unsupported',
  'source_missing',
  'invalid_path',
  'not_regular_file',
  ...SCAN_REASONS,
];

const REASONS_BY_KIND: Partial<Record<JobKind, string[]>> = {
  scan: ['file_busy', ...SCAN_REASONS],
  find_duplicates: DUPLICATE_REASONS,
  tag: TAG_REASONS,
  archive_music: ARCHIVE_REASONS,
  refine: REFINE_REASONS,
};

export function filterReasonsFor(kind: JobKind): string[] {
  return [...(REASONS_BY_KIND[kind] ?? []), 'file_busy_timeout'];
}
