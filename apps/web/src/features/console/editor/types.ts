import type { components } from '../../../api/schema';
import type { FileRecord, Job, RefinementPreview, RefinementRequest } from '../../../api/types';

type Schemas = components['schemas'];

export type EditField = Schemas['EditField'];
export type EditableTags = Schemas['EditableTags'];
export type Catalog = Schemas['Catalog'];
export type SearchKind = Schemas['SearchKind'];
export type ReleaseSummary = Schemas['ReleaseSummary'];
export type ReleaseScope = Schemas['ReleaseScope'];
export type TagPatch = Schemas['TagPatch'];
export type TagField = Schemas['TagField'];
export type LyricEdit = Schemas['LyricEdit'];
export type LyricVersion = Schemas['LyricVersion'];
export type { FileRecord, Job, RefinementPreview, RefinementRequest };

/** The file the single-file editor works on. Tags a file does not have are null or blank. */
export interface EditorFile {
  file_id: string;
  path: string;
  /** Opaque version of the inspected file. A save is refused when the file has changed since. */
  revision: string;
  tags: EditableTags;
  has_cover: boolean;
  has_front_cover?: boolean;
  front_cover_unavailable?: boolean;
  lyrics_bytes?: number | null;
  lyric_versions?: LyricVersion[];
  /** Fields that online imports and automatic tasks leave alone. `artwork` locks the cover. */
  locked_fields?: TagField[];
}

export interface EditorRelease {
  release: ReleaseSummary;
  tracks: EditableTags[];
  track_urls?: Schemas['VersionedRelease']['track_urls'];
  /** Pins the release content the user reviewed. */
  revision: string;
}

/** The server calls the editor needs. The shared client satisfies this, and tests pass fakes. */
export interface EditorApi {
  getRefinementFile(fileId: string, signal?: AbortSignal): Promise<EditorFile>;
  refinementCoverUrl(fileId: string, revision: string): string;
  lookupFiles(ids: readonly string[], signal?: AbortSignal): Promise<FileRecord[]>;
  previewRefinement(body: RefinementRequest, signal?: AbortSignal): Promise<RefinementPreview>;
  confirmRefinement(confirmationId: string, rememberConfiguration?: boolean): Promise<Job>;
  getJob(id: string, signal?: AbortSignal): Promise<Job>;
  listCatalogs(signal?: AbortSignal): Promise<Catalog[]>;
  searchReleases(query: { source: Catalog; q: string; kind: SearchKind }, signal?: AbortSignal): Promise<ReleaseSummary[]>;
  getRelease(source: Catalog, id: string, preferCache: boolean, signal?: AbortSignal): Promise<EditorRelease>;
  getReleaseCover(source: Catalog, id: string, signal?: AbortSignal): Promise<Blob | null>;
  updateTagLocks(body: { file_id: string; revision: string; expected: TagField[]; locked_fields: TagField[] }): Promise<TagField[]>;
}

/** What the parent shell passes to every editor mode. */
export interface EditorCallbacks {
  /** Called once the server has accepted the edit job, so the queue can show it at once. */
  onJobCreated: (job: Job) => void;
  /** Opens the job the editor started. Without it the "View job" link is hidden. */
  onViewJob?: (job: Job) => void;
  /** True while the editor holds unsaved input or a reviewed change that was not started. */
  onDirtyChange?: (dirty: boolean) => void;
  /**
   * Where the submit actions go. Undefined keeps them in a sticky footer inside the editor body. An element
   * moves them into the shell's inspector footer, and null waits for that element to exist.
   */
  footerHost?: HTMLElement | null;
}

/** How a selection relates to what the list shows, from the selection review of the list. */
export interface SelectionScope {
  /** Selected files that the current filters hide. */
  hidden: number;
  /** Selected files that cannot be edited now. */
  unavailable: number;
}
