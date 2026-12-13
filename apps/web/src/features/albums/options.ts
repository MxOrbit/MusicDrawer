import type { AttachmentPolicy, GroupAlbumsOptions } from '../../api/types';

export const GROUP_ALBUMS_STORAGE_KEY = 'musicdrawer.group-albums-options';

/** What a track does for a release other than its first one. */
export const RELEASE_MODES = ['first', 'link', 'copy'] as const;
export type ReleaseMode = (typeof RELEASE_MODES)[number];

/** The group-into-albums form as the user edits it. The API options are derived from it with toGroupAlbumsOptions. */
export interface GroupAlbumsForm {
  updateCue?: boolean;
  attachmentPolicy?: AttachmentPolicy;
  /** Root-relative destination folder. An empty string is the music root. */
  destination: string;
  releaseMode: ReleaseMode;
  /** An existing album folder that also receives links, where an empty string is the music root and null means the extra folder is off. It stays in the form while another mode is chosen, but only link mode sends it. It applies to one job or rule, so it is never stored in the browser. */
  additionalDirectory: string | null;
}

export const DEFAULT_GROUP_ALBUMS_FORM: GroupAlbumsForm = {
  destination: '',
  releaseMode: 'first',
  additionalDirectory: null,
};

function isReleaseMode(value: unknown): value is ReleaseMode {
  return RELEASE_MODES.some((mode) => mode === value);
}

/** Converts a form to API options. The extra folder only applies in link mode, so it is sent as null with another mode. */
export function toGroupAlbumsOptions(form: GroupAlbumsForm): GroupAlbumsOptions {
  return {
    destination: form.destination,
    ...(form.updateCue === undefined ? {} : { update_cue: form.updateCue }),
    ...(form.attachmentPolicy === undefined ? {} : { attachment_policy: form.attachmentPolicy }),
    release_mode: form.releaseMode,
    additional_directory: form.releaseMode === 'link' ? form.additionalDirectory : null,
  };
}

/** Rebuilds the form a saved set of API options was made from. The server always returns release_mode, filling in first for rules saved before it existed. */
export function toGroupAlbumsForm(options: GroupAlbumsOptions): GroupAlbumsForm {
  return {
    destination: options.destination,
    ...(options.update_cue === undefined ? {} : { updateCue: options.update_cue }),
    ...(options.attachment_policy === undefined ? {} : { attachmentPolicy: options.attachment_policy }),
    releaseMode: options.release_mode,
    additionalDirectory: options.release_mode === 'link' ? options.additional_directory ?? null : null,
  };
}

export function serializeGroupAlbumsForm(form: GroupAlbumsForm): string {
  return JSON.stringify({ destination: form.destination, releaseMode: form.releaseMode });
}

/** Reads the remembered form. A value saved before the three-way choice only held a link checkbox. */
export function parseStoredGroupAlbumsForm(raw: string | undefined): GroupAlbumsForm {
  try {
    const parsed: unknown = raw === undefined ? null : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null) {
      const stored = parsed as Record<string, unknown>;
      return {
        destination: typeof stored.destination === 'string' ? stored.destination : DEFAULT_GROUP_ALBUMS_FORM.destination,
        releaseMode: isReleaseMode(stored.releaseMode)
          ? stored.releaseMode
          : stored.linkOtherReleases === true
            ? 'link'
            : DEFAULT_GROUP_ALBUMS_FORM.releaseMode,
        additionalDirectory: DEFAULT_GROUP_ALBUMS_FORM.additionalDirectory,
      };
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_GROUP_ALBUMS_FORM;
}
