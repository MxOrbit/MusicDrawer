import type { TFunction } from 'i18next';
import type { ApiError } from '../../api/errors';
import { processedCount, type FileResult, type Job, type JobKind } from '../../api/types';

export function jobScopeLabel(t: TFunction, job: Job): string {
  if (job.selected_count != null) return t('actions.scope', { count: job.selected_count });
  return job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`;
}

/** Album jobs can also have a folder result for recovered attachments. */
export function progressLabel(t: TFunction, job: Job, sidebar = false): string {
  const count = processedCount(job);
  if (job.kind === 'archive_albums' || job.kind === 'group_albums' || job.kind === 'archive_music') {
    return t('detail.resultCount', { count });
  }
  return t(sidebar ? 'queue.processed' : 'detail.processedSoFar', { count });
}

export function reasonLabel(t: TFunction, code: string): string {
  return t(`reasons.${code}`, { defaultValue: t('reasons.unknown', { code }) });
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
  return field === 'artwork' ? t('tagging.artwork') : t(`refinement.fields.${field}`, { defaultValue: field });
}

export function errorLabel(t: TFunction, error: ApiError): string {
  return error.code === null
    ? t('errors.http', { status: error.status })
    : t(`errors.${error.code}`, { defaultValue: t('errors.unknown', { code: error.code }) });
}

const SCAN_REASONS = ['read_failed', 'discovery_failed', 'source_file_changed'];

const DUPLICATE_REASONS = ['duplicate_deleted', 'fingerprint_unavailable_for_file', 'duplicate_link_skipped', 'file_busy', ...SCAN_REASONS];

const RENAME_REASONS = [
  'missing_tags',
  'destination_exists',
  'cross_device',
  'rename_failed',
  'rename_unverified',
  'rename_conflict',
  'rename_incomplete',
  'lyrics_conflict',
  'source_missing',
  'invalid_filename',
  'invalid_path',
  'not_regular_file',
  ...SCAN_REASONS,
];

const ARCHIVE_REASONS = [
  'album_track_excluded',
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

const ALBUM_LINK_REASONS = [
  'album_link_conflict',
  'album_link_failed',
  'album_link_pending',
  'album_link_unsupported',
];

const ALBUM_COPY_REASONS = [
  'album_copy_conflict',
  'album_copy_failed',
];

export const ALBUM_ORGANIZATION_REASONS = [
  'album_merged', 'album_collision_kept', 'album_partial', 'album_disambiguated',
  'album_attachments_recovered', 'album_attachment_failed',
] as const;

const ARCHIVE_ALBUMS_REASONS = [
  ...ALBUM_LINK_REASONS,
  'directory_unavailable',
  'album_partial_selection',
  'album_incomplete_metadata',
  'missing_tags',
  'album_mixed_releases',
  ...ALBUM_ORGANIZATION_REASONS,
  'album_dependency_cycle',
  'album_date_conflict',
  'album_metadata_ambiguous',
  'album_archive_unsafe',
  'destination_exists',
  'cross_device',
  'album_archive_conflict',
  'album_archive_unsupported',
  'album_archive_pending',
  'album_archive_failed',
  'invalid_filename',
  ...SCAN_REASONS,
];

const GROUP_ALBUMS_REASONS = [
  ...ALBUM_ORGANIZATION_REASONS,
  'album_joined',
  'directory_unavailable',
  'missing_tags',
  'album_metadata_ambiguous',
  'destination_exists',
  'cross_device',
  'group_failed',
  'group_unverified',
  ...ALBUM_LINK_REASONS,
  ...ALBUM_COPY_REASONS,
  'archive_conflict',
  'archive_incomplete',
  'archive_failed',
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

const REASONS_BY_KIND: Record<JobKind, string[]> = {
  scan: ['file_busy', ...SCAN_REASONS],
  find_duplicates: DUPLICATE_REASONS,
  rename: RENAME_REASONS,
  tag: TAG_REASONS,
  archive_tracks: ARCHIVE_REASONS,
  group_albums: GROUP_ALBUMS_REASONS,
  archive_albums: ARCHIVE_ALBUMS_REASONS,
  archive_music: [...new Set([
    'album_assignment_ambiguous', 'filename_preserved', 'non_album_track_excluded', 'archive_peer_changed',
    ...ARCHIVE_REASONS, ...GROUP_ALBUMS_REASONS, ...ARCHIVE_ALBUMS_REASONS, ...RENAME_REASONS,
  ])],
  refine: REFINE_REASONS,
};

export function filterReasonsFor(kind: JobKind): string[] {
  return [...REASONS_BY_KIND[kind], 'file_busy_timeout'];
}
