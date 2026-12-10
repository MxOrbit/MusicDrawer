import type { GroupAlbumsOptions } from '../../api/types';

export const GROUP_ALBUMS_STORAGE_KEY = 'musicdrawer.group-albums-options';

/** The group-into-albums form as the user edits it. The API options are derived from it with toGroupAlbumsOptions. */
export interface GroupAlbumsForm {
  /** Root-relative destination folder. An empty string is the music root. Null until the user chooses one. */
  destination: string | null;
  linkOtherReleases: boolean;
  /** An existing album folder that also receives links. It belongs to one selection, so it is never stored. */
  additionalDirectory: string | null;
}

export const DEFAULT_GROUP_ALBUMS_FORM: GroupAlbumsForm = {
  destination: null,
  linkOtherReleases: false,
  additionalDirectory: null,
};

export function isGroupAlbumsFormValid(form: GroupAlbumsForm): boolean {
  return form.destination !== null;
}

/** Converts a valid form to API options. The destination must have been chosen. An extra folder, where an empty string is the music root, only applies while links are on. */
export function toGroupAlbumsOptions(form: GroupAlbumsForm & { destination: string }): GroupAlbumsOptions {
  return {
    destination: form.destination,
    link_other_releases: form.linkOtherReleases,
    additional_directory: form.linkOtherReleases ? form.additionalDirectory : null,
  };
}

/** Rebuilds the form a saved set of API options was made from. */
export function toGroupAlbumsForm(options: GroupAlbumsOptions): GroupAlbumsForm {
  return {
    destination: options.destination,
    linkOtherReleases: options.link_other_releases ?? DEFAULT_GROUP_ALBUMS_FORM.linkOtherReleases,
    additionalDirectory: options.additional_directory ?? null,
  };
}

export function serializeGroupAlbumsForm(form: GroupAlbumsForm): string {
  return JSON.stringify({ destination: form.destination, linkOtherReleases: form.linkOtherReleases });
}

export function parseStoredGroupAlbumsForm(raw: string | undefined): GroupAlbumsForm {
  try {
    const parsed: unknown = raw === undefined ? null : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null) {
      const stored = parsed as Record<string, unknown>;
      return {
        destination: typeof stored.destination === 'string' ? stored.destination : DEFAULT_GROUP_ALBUMS_FORM.destination,
        linkOtherReleases:
          typeof stored.linkOtherReleases === 'boolean' ? stored.linkOtherReleases : DEFAULT_GROUP_ALBUMS_FORM.linkOtherReleases,
        additionalDirectory: null,
      };
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_GROUP_ALBUMS_FORM;
}
