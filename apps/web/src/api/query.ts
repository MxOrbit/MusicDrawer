import type { components } from './schema';

type Schemas = components['schemas'];

export type MissingTag = Schemas['MissingTag'];
export type MissingTagCounts = Schemas['MissingTagCounts'];
export const MISSING_TAGS: readonly MissingTag[] = ['title', 'artist', 'album', 'artwork', 'lyrics'];

export type TagFilterField = 'title' | 'artist' | 'album' | 'album_artist' | 'date' | 'disc' | 'track';
export const TAG_FILTER_FIELDS: readonly TagFilterField[] = ['title', 'artist', 'album', 'album_artist', 'date', 'disc', 'track'];
export const NUMERIC_FILTER_FIELDS: readonly TagFilterField[] = ['disc', 'track'];

export interface TagCondition {
  field: TagFilterField;
  value: string;
}

/** What a list shows. The same definition feeds listing, selecting and counting. */
export interface ListQuery {
  /** Library only. Empty selects the music root. */
  directory?: string;
  q: string;
  conditions: readonly TagCondition[];
  /** A field missing from the current, readable file. */
  missing?: MissingTag;
  /** Job results only. A narrower reason that applies on top of the outcomes. */
  reason?: string;
  /** Job results only. An empty list matches no result. Left out, the server hides unchanged results. */
  outcomes?: readonly Schemas['JobOutcome'][];
}

/** The named query fields shared by listing and selection. Unset values are omitted. */
export type QueryFields = { [Key in keyof Schemas['BrowseQuery']]?: NonNullable<Schemas['BrowseQuery'][Key]> };

export function queryFields(query: ListQuery): QueryFields {
  const fields: QueryFields = {};
  if (query.directory !== undefined) fields.directory = query.directory;
  if (query.q.trim() !== '') fields.q = query.q.trim();
  if (query.missing) fields.missing = query.missing;
  for (const { field, value } of query.conditions) {
    if (NUMERIC_FILTER_FIELDS.includes(field)) {
      const number = Number(value);
      if (Number.isInteger(number) && number >= 0) fields[field as 'disc' | 'track'] = number;
    } else {
      fields[field as 'title'] = value;
    }
  }
  if (query.reason !== undefined) fields.reason = query.reason;
  if (query.outcomes !== undefined) fields.outcomes = query.outcomes.join(',');
  return fields;
}
