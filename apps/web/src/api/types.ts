import type { components } from './schema';

export type Job = components['schemas']['Job'];
export type JobOrigin = NonNullable<Job['origin']>;
export type SourceTrigger = components['schemas']['Trigger'];
export type JobItem = components['schemas']['JobItem'];
export type JobKind = Job['kind'];
export type JobStatus = Job['status'];
export type ItemStatus = JobItem['status'];
export type RenameOptions = NonNullable<Job['options']>;
export type ArchiveOptions = NonNullable<Job['archive']>;
export type GroupAlbumsOptions = components['schemas']['GroupAlbumsOptions'];
export type ArchiveAlbumsOptions = components['schemas']['ArchiveAlbumsOptions'];
export type DuplicateOptions = components['schemas']['DuplicateOptions'];
export type DuplicateGroup = components['schemas']['DuplicateGroup'];
export type DuplicateFile = components['schemas']['DuplicateFile'];
export type DuplicatePair = components['schemas']['DuplicatePair'];
export type DuplicateEvidence = components['schemas']['DuplicateEvidence'];
export type DuplicateState = components['schemas']['DuplicateState'];
export type DuplicatePreview = components['schemas']['DuplicatePreview'];
export type DuplicateMatchLevel = components['schemas']['MatchLevel'];
type ApiTaggingOptions = NonNullable<Job['tagging']>;
export type MatchMode = NonNullable<ApiTaggingOptions['match_mode']>;
/** Tagging options with the server defaults filled in. A missing catalog means the default, MusicBrainz. */
export type TaggingOptions = Required<Pick<ApiTaggingOptions, 'match_mode' | 'overwrite'>> & Pick<ApiTaggingOptions, 'catalog'>;
export type CreateJobRequest = components['schemas']['CreateJob'];
export type TagSelection = NonNullable<CreateJobRequest['selection']>;
/** Files of a job per stable reason code. A reason that is absent from the map has no files. */
export type ReasonCounts = Record<string, number>;
export type MediaSummary = NonNullable<JobItem['media']>;

export function currentPath(item: Pick<JobItem, 'path' | 'actual_path'>): string {
  return item.actual_path === '' ? item.path : item.actual_path;
}

export function hasMetadata(media: MediaSummary | null | undefined): boolean {
  if (media === null || media === undefined) {
    return false;
  }
  const hasText = [media.title, media.artist, media.album, media.album_artist, media.date].some((value) => value !== null && value !== undefined && value !== '');
  const hasTrack = [media.track, media.disc].some((value) => value !== null && value !== undefined);
  const hasLyrics = media.lyrics_bytes !== null && media.lyrics_bytes !== undefined;
  return hasText || hasTrack || hasLyrics || media.has_cover;
}

export const ACTIVE_JOB_STATUSES: readonly JobStatus[] = ['queued', 'running'];

export function isJobActive(job: Pick<Job, 'status'>): boolean {
  return ACTIVE_JOB_STATUSES.includes(job.status);
}

export function processedCount(job: Job): number {
  return job.updated + job.unchanged + job.skipped + job.failed;
}

export type SourceSchedule = components['schemas']['DailySchedule'];
export type Source = components['schemas']['Source'];
export type SourceConfig = components['schemas']['SourceConfig'];
export type SourceAction = components['schemas']['SourceAction'];
export type SourceActionKind = SourceAction['kind'];
