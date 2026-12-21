import { ApiError } from '../../../api/errors';

const KNOWN_CODES = [
  'refinement_changed',
  'refinement_file_unavailable',
  'refinement_release_changed',
  'refinement_confirmation_unavailable',
  'invalid_refinement',
  'catalog_rate_limited',
  'catalog_verification_required',
  'catalog_unavailable',
  'catalog_failed',
  'catalog_paused',
  'lyrics_locked',
  'release_not_found',
] as const;

export type EditorErrorCode = (typeof KNOWN_CODES)[number];

/** The error code a failed request carries, when the editor has a message for it. */
export function editorErrorCode(error: unknown): EditorErrorCode | null {
  if (!(error instanceof ApiError)) {
    return null;
  }
  return KNOWN_CODES.find((code) => code === error.code) ?? null;
}

/** The translation key of the message for a failed request. */
export function editorErrorKey(error: unknown): string {
  return `editorCommon.errors.${editorErrorCode(error) ?? 'generic'}`;
}
