import type { components } from './schema';

type Schemas = components['schemas'];

export type Catalog = Schemas['Catalog'];
export type SearchKind = Schemas['SearchKind'];
export type EditField = Schemas['EditField'];
export type EditableTags = Schemas['EditableTags'];
export type RefinementFolder = Schemas['RefinementFolder'];
export type ReleaseSummary = Schemas['ReleaseSummary'];
export type CreateRefinementJob = Schemas['CreateRefinementJob'];

export type RefinementEdit = Schemas['RefinementEdit'];
export type ApiRefinementFile = Schemas['RefinementFile'];
export type ApiReleaseDetail = Schemas['ReleaseDetail'];

/** Tags prepared for editing. A tag the file does not have is the empty string, or null for numbers and lyrics. */
export interface TagValues {
  title: string;
  artist: string;
  album: string;
  album_artist: string;
  date: string;
  recording_id: string;
  release_id: string;
  lyrics: string | null;
  track: number | null;
  disc: number | null;
}

export interface RefinementFile {
  path: string;
  revision: string;
  tags: TagValues;
  has_cover: boolean;
  lyrics_bytes: number | null;
}

export interface ReleaseDetail {
  release: ReleaseSummary;
  tracks: TagValues[];
}

/** Every tag the API sends may be null, which the editor shows as an empty field. */
export function normalizeTags(raw: EditableTags | null | undefined): TagValues {
  return {
    title: raw?.title ?? '',
    artist: raw?.artist ?? '',
    album: raw?.album ?? '',
    album_artist: raw?.album_artist ?? '',
    date: raw?.date ?? '',
    recording_id: raw?.recording_id ?? '',
    release_id: raw?.release_id ?? '',
    lyrics: raw?.lyrics ?? null,
    track: raw?.track ?? null,
    disc: raw?.disc ?? null,
  };
}

export function normalizeFile(raw: ApiRefinementFile): RefinementFile {
  return { ...raw, tags: normalizeTags(raw.tags), lyrics_bytes: raw.lyrics_bytes ?? null };
}

export function normalizeDetail(raw: ApiReleaseDetail): ReleaseDetail {
  return { release: raw.release, tracks: raw.tracks.map(normalizeTags) };
}
