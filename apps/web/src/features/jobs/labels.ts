import type { TFunction } from 'i18next';
import type { ApiError } from '../../api/errors';
import type { JobKind } from '../../api/types';

export function reasonLabel(t: TFunction, code: string): string {
  return t(`reasons.${code}`, { defaultValue: t('reasons.unknown', { code }) });
}

export function tagFieldLabel(t: TFunction, field: string): string {
  return t(`tagFields.${field}`, { defaultValue: field });
}

export function errorLabel(t: TFunction, error: ApiError): string {
  return error.code === null ? error.message : t(`errors.${error.code}`, { defaultValue: error.code });
}

const SCAN_REASONS = ['read_failed', 'discovery_failed'];

const RENAME_REASONS = [
  'missing_tags',
  'destination_exists',
  'rename_failed',
  'rename_unverified',
  'rename_conflict',
  'rename_incomplete',
  'lyrics_conflict',
  'source_changed',
  'source_missing',
  'invalid_filename',
  'invalid_path',
  'not_regular_file',
  ...SCAN_REASONS,
];

export function filterReasonsFor(kind: JobKind): string[] {
  return kind === 'rename' ? RENAME_REASONS : SCAN_REASONS;
}
