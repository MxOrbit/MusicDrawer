import type { components } from './schema';

type Schemas = components['schemas'];

export type Catalog = Schemas['Catalog'];
export type SearchKind = Schemas['SearchKind'];
export type EditField = Schemas['EditField'];
export type EditableTags = Schemas['EditableTags'];
export type ReleaseSummary = Schemas['ReleaseSummary'];
export type TagField = Schemas['TagField'];

export type ApiRefinementFile = Schemas['RefinementFileView'];
export type ApiReleaseDetail = Schemas['VersionedRelease'];

/** Tags prepared for editing. A tag the file does not have is the empty string, or null for numbers and lyrics. */
export interface TagValues {
  title: string;
  artist: string;
  album: string;
  album_artist: string;
  date: string;
  genre?: string;
  composer?: string;
  lyricist?: string;
  conductor?: string;
  isrc?: string;
  publisher?: string;
  copyright?: string;
  recording_id: string;
  release_id: string;
  lyrics: string | null;
  track: number | null;
  disc: number | null;
}

export interface RefinementFile {
  file_id: string;
  path: string;
  revision: string;
  tags: TagValues;
  has_cover: boolean;
  lyrics_bytes: number | null;
  /** Fields that online imports and automatic tasks leave alone. Manual edits may still change them. */
  locked_fields: TagField[];
}

export interface ReleaseDetail {
  release: ReleaseSummary;
  tracks: TagValues[];
  track_urls?: ApiReleaseDetail['track_urls'];
  /** Pins the release content that the user reviewed. */
  revision: string;
}

/** Every tag the API sends may be null, which the editor shows as an empty field. */
export function normalizeTags(raw: EditableTags | null | undefined): TagValues {
  return {
    title: raw?.title ?? '',
    artist: raw?.artist ?? '',
    album: raw?.album ?? '',
    album_artist: raw?.album_artist ?? '',
    date: raw?.date ?? '',
    genre: raw?.genre ?? '',
    composer: raw?.composer ?? '',
    lyricist: raw?.lyricist ?? '',
    conductor: raw?.conductor ?? '',
    isrc: raw?.isrc ?? '',
    publisher: raw?.publisher ?? '',
    copyright: raw?.copyright ?? '',
    recording_id: raw?.recording_id ?? '',
    release_id: raw?.release_id ?? '',
    lyrics: raw?.lyrics ?? null,
    track: raw?.track ?? null,
    disc: raw?.disc ?? null,
  };
}

export function normalizeFile(raw: ApiRefinementFile): RefinementFile {
  return { ...raw, tags: normalizeTags(raw.tags), lyrics_bytes: raw.lyrics_bytes ?? null, locked_fields: raw.locked_fields ?? [] };
}

export function normalizeDetail(raw: ApiReleaseDetail): ReleaseDetail {
  return { release: raw.release, tracks: raw.tracks.map(normalizeTags), track_urls: raw.track_urls, revision: raw.revision };
}
