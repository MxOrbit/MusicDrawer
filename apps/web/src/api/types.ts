import type { components } from './schema';

export type Job = components['schemas']['Job'];
export type JobKind = Job['kind'];
export type JobStatus = Job['status'];
export type JobRecovery = components['schemas']['JobRecovery'];
export type JobPhase = components['schemas']['JobPhase'];
export type JobProgress = components['schemas']['JobProgress'];
export type QueueNode = components['schemas']['QueueNode'];
export type JobAttempt = components['schemas']['JobAttempt'];
export type WorkflowStepSummary = components['schemas']['WorkflowStepSummary'];
export type WorkflowSummary = components['schemas']['WorkflowSummary'];
export type CancelScope = components['schemas']['CancelScope'];
export type CancelPreview = components['schemas']['CancelPreview'];
export type CancelJob = components['schemas']['CancelJob'];
export type QueueBlocker = components['schemas']['QueueBlocker'];
export type JobTrigger = components['schemas']['JobTrigger'];
export type JobOrigin = NonNullable<Job['origin']>;
export type FileRecord = components['schemas']['FileRecord'];
export type FileResult = components['schemas']['FileResult'];
export type JobFile = components['schemas']['JobFile'];
export type InventoryChange = components['schemas']['InventoryChange'];
export type FileAvailability = components['schemas']['FileAvailability'];
export type FileScanResult = components['schemas']['FileScanResult'];
export type SelectionReview = components['schemas']['SelectionReview'];
export type RefinementPreview = components['schemas']['RefinementPreview'];
export type RefinementRequest = components['schemas']['RefinementRequest'];
export type FileJobKind = Extract<JobKind, 'scan' | 'tag' | 'find_duplicates' | 'archive_music'>;
export type ConsoleJobKind = FileJobKind | Extract<JobKind, 'cleanup_scan'>;
export type ItemStatus = components['schemas']['ItemStatus'];
export type JobOutcome = components['schemas']['JobOutcome'];
export type JobOutcomeCount = components['schemas']['JobOutcomeCount'];
export type JobFileDetails = components['schemas']['JobFileDetails'];
export type FileErrorDetail = JobFileDetails['file_errors'][number];
export type SourceDiagnostic = JobFileDetails['sources'][number];
export type SourceOutcome = SourceDiagnostic['outcome'];
export type MusicArchiveOptions = components['schemas']['MusicArchiveOptions'];
export type AlbumRule = NonNullable<MusicArchiveOptions['albums']>;
export type TrackRule = NonNullable<MusicArchiveOptions['tracks']>;
export type AttachmentPolicy = NonNullable<AlbumRule['attachment_policy']>;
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
export type CreateJobRequest = components['schemas']['CreateJob'] & { kind: ConsoleJobKind };
export type TaskRule = components['schemas']['TaskRule'];
export type RuleConfig = components['schemas']['RuleConfig'];
export type RuleReference = components['schemas']['RuleReference'];
export type ArchivePreferences = components['schemas']['ArchivePreferences'];
export type TaggingPreferences = components['schemas']['TaggingPreferences'];
/** Files of a job per stable reason code. A reason that is absent from the map has no files. */
export type ReasonCounts = Record<string, number>;
export type MediaSummary = components['schemas']['Media'];

export const ACTIVE_JOB_STATUSES: readonly JobStatus[] = ['queued', 'running'];

export function isJobActive(job: Pick<Job, 'status'>): boolean {
  return ACTIVE_JOB_STATUSES.includes(job.status);
}

export function isMainQueueNode(node: QueueNode): boolean {
  return !node.deletion && !node.cleanup_operation;
}

export function processedCount(job: Job): number {
  return job.updated + job.unchanged + job.skipped + job.failed;
}

export type Source = components['schemas']['Source'];
export type SourceConfig = components['schemas']['SourceConfig'];
export type AutomationPlan = components['schemas']['AutomationPlan'];
export type PlanStep = components['schemas']['PlanStep'];
export type PlanTrigger = components['schemas']['PlanTrigger'];
export type StepTask = components['schemas']['StepTask'];
export type StepMode = components['schemas']['StepMode'];
export type Schedule = components['schemas']['Schedule'];
export type SourceView = components['schemas']['SourceView'];
export type ListenerView = components['schemas']['ListenerView'];
export type ListenerBatch = components['schemas']['ListenerBatch'];
export type AffectedRuns = components['schemas']['RunImpact'];

export function hasMetadata(media: MediaSummary | null | undefined): media is MediaSummary {
  if (media === null || media === undefined) {
    return false;
  }
  const hasText = [media.title, media.artist, media.album, media.album_artist, media.date].some((value) => value !== null && value !== undefined && value !== '');
  const hasTrack = [media.track, media.disc].some((value) => value !== null && value !== undefined);
  const hasLyrics = media.lyrics_bytes !== null && media.lyrics_bytes !== undefined;
  return hasText || hasTrack || hasLyrics || media.has_cover;
}
