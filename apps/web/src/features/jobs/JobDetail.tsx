import { Alert, Button, Group, Loader, Stack, Text, Title } from '@mantine/core';
import { useEffect, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import { isJobActive, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { DEFAULT_ALBUM_FOLDER_TEMPLATE } from '../albumArchive/options';
import { DEFAULT_ARCHIVE_FOLDER_TEMPLATE } from '../archive/options';
import { DuplicatesPanel } from '../duplicates/DuplicatesPanel';
import { catalogName } from '../tagging/catalogs';
import { normalizeTagging } from '../tagging/options';
import { FilesPanel } from './FilesPanel';
import classes from './JobDetail.module.css';
import { JobCancelButton, JobOriginText, JobProgress } from './JobRunStatus';
import { JobStatisticsPanel } from './JobStatistics';
import { errorLabel, reasonLabel, selectedTagFieldLabel } from './labels';
import { useJob, useReasonCounts, useRefreshItemsOnProgress } from './queries';
import { StatusBadge } from './StatusBadge';

interface JobDetailProps {
  jobId: string;
  focusRequested: boolean;
  onFocused: () => void;
  onJobCreated: (job: Job) => void;
  onEditFiles: (paths: string[]) => void;
}

export function JobDetail({ jobId, focusRequested, onFocused, onJobCreated, onEditFiles }: JobDetailProps) {
  const { t } = useTranslation();
  const job = useJob(jobId);

  if (job.data !== undefined) {
    return (
      <JobWorkspace
        key={job.data.id}
        job={job.data}
        focusRequested={focusRequested}
        onFocused={onFocused}
        onJobCreated={onJobCreated}
        onEditFiles={onEditFiles}
      />
    );
  }
  if (job.isError) {
    const notFound = job.error instanceof ApiError && job.error.status === 404;
    return (
      <Alert color="red" role="alert">
        <Group justify="space-between">
          <Text size="sm">
            {notFound
              ? t('detail.notFound')
              : job.error instanceof ApiError
                ? errorLabel(t, job.error)
                : t('detail.loadFailed')}
          </Text>
          {notFound ? null : (
            <Button size="compact-sm" variant="default" onClick={() => void job.refetch()}>
              {t('detail.retry')}
            </Button>
          )}
        </Group>
      </Alert>
    );
  }
  return (
    <Group justify="center" p="xl" role="status" aria-label={t('detail.loading')}>
      <Loader size="sm" />
    </Group>
  );
}

interface CountTileProps {
  label: string;
  /** Undefined while the count is still being loaded. */
  value: number | undefined;
}

function CountTile({ label, value }: CountTileProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  return (
    <div className={classes.tile}>
      <dt className={classes.tileLabel}>{label}</dt>
      <dd className={classes.tileValue}>{value === undefined ? t('counts.pending') : format.number(value)}</dd>
    </div>
  );
}

interface JobWorkspaceProps {
  job: Job;
  focusRequested: boolean;
  onFocused: () => void;
  onJobCreated: (job: Job) => void;
  onEditFiles: (paths: string[]) => void;
}

function JobWorkspace({ job, focusRequested, onFocused, onJobCreated, onEditFiles }: JobWorkspaceProps) {
  const { t, i18n } = useTranslation();
  const format = useFormatters();
  const heading = useRef<HTMLHeadingElement>(null);

  useEffect(() => {
    if (focusRequested) {
      heading.current?.focus();
      heading.current?.scrollIntoView({ block: 'start' });
      onFocused();
    }
  }, [focusRequested, onFocused]);

  useRefreshItemsOnProgress(job);
  const reasonCounts = useReasonCounts(job, job.kind === 'archive_tracks' || job.kind === 'group_albums' || job.kind === 'archive_albums').data;
  const active = isJobActive(job);
  const tagging = normalizeTagging(job.tagging);
  const formatList = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language);

  return (
    <Stack gap="lg">
      <section aria-labelledby="job-heading" className={classes.summary}>
        <Group justify="space-between" align="flex-start" wrap="wrap">
          <div>
            <Title order={2} id="job-heading" tabIndex={-1} ref={heading}>
              {t(`jobKind.${job.kind}`)}
            </Title>
            <Text size="sm" c="dimmed">
              {t('jobControl.submitted', { when: format.dateTime(job.created_at) })}
            </Text>
          </div>
          <Stack gap="xs" align="flex-end">
            <StatusBadge status={job.status} />
            <JobCancelButton job={job} />
          </Stack>
        </Group>

        <dl className={classes.facts}>
          <div>
            <dt>{t('detail.folder')}</dt>
            <dd className={classes.path}>{job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`}</dd>
          </div>
          <div>
            <dt>{t('detail.startedBy')}</dt>
            <dd><JobOriginText job={job} /></dd>
          </div>
          {job.kind === 'rename' ? (
            <>
              <div>
                <dt>{t('detail.withAlbum')}</dt>
                <dd className={classes.path}>{job.options.album_template}</dd>
              </div>
              <div>
                <dt>{t('detail.withoutAlbum')}</dt>
                <dd className={classes.path}>{job.options.loose_template}</dd>
              </div>
            </>
          ) : null}
          {job.kind === 'archive_tracks' && job.archive ? (
            <>
              <div>
                <dt>{t('detail.destination')}</dt>
                <dd className={classes.path}>
                  {job.archive.destination === '' ? t('directoryPicker.root') : `/${job.archive.destination}`}
                </dd>
              </div>
              <div>
                <dt>{t('detail.archiveFolders')}</dt>
                <dd className={classes.path}>
                  {job.archive.directory_template === ''
                    ? t('detail.archiveFoldersNone')
                    : (job.archive.directory_template ?? DEFAULT_ARCHIVE_FOLDER_TEMPLATE)}
                </dd>
              </div>
              <div>
                <dt>{t('detail.archiveNames')}</dt>
                <dd className={classes.path}>{job.archive.filename_template ?? t('detail.archiveNamesKept')}</dd>
              </div>
              <div>
                <dt>{t('detail.albumTracks')}</dt>
                <dd>{job.archive.include_album_tracks ? t('detail.albumTracksIncluded') : t('detail.albumTracksLeftOut')}</dd>
              </div>
            </>
          ) : null}
          {job.kind === 'group_albums' && job.group_albums ? (
            <>
              <div>
                <dt>{t('detail.destination')}</dt>
                <dd className={classes.path}>
                  {job.group_albums.destination === '' ? t('directoryPicker.root') : `/${job.group_albums.destination}`}
                </dd>
              </div>
              <div>
                <dt>{t('detail.otherReleases')}</dt>
                <dd>{job.group_albums.link_other_releases ? t('detail.otherReleasesLinked') : t('detail.otherReleasesLeftOut')}</dd>
              </div>
              {job.group_albums.additional_directory === null || job.group_albums.additional_directory === undefined ? null : (
                <div>
                  <dt>{t('detail.additionalFolder')}</dt>
                  <dd className={classes.path}>
                    {job.group_albums.additional_directory === ''
                      ? t('directoryPicker.root')
                      : `/${job.group_albums.additional_directory}`}
                  </dd>
                </div>
              )}
            </>
          ) : null}
          {job.kind === 'archive_albums' && job.archive_albums ? (
            <>
              <div>
                <dt>{t('detail.destination')}</dt>
                <dd className={classes.path}>
                  {job.archive_albums.destination === '' ? t('directoryPicker.root') : `/${job.archive_albums.destination}`}
                </dd>
              </div>
              <div>
                <dt>{t('detail.albumFolders')}</dt>
                <dd className={classes.path}>{job.archive_albums.directory_template ?? DEFAULT_ALBUM_FOLDER_TEMPLATE}</dd>
              </div>
            </>
          ) : null}
          {job.kind === 'find_duplicates' ? (
            <div>
              <dt>{t('detail.matching')}</dt>
              <dd>{job.duplicates?.include_weak ? t('detail.matchingWeak') : t('detail.matchingStrict')}</dd>
            </div>
          ) : null}
          {job.kind === 'tag' ? (
            <>
              <div>
                <dt>{t('jobControl.sourceOrder')}</dt>
                <dd>{formatList.format(tagging.catalogs.map((catalog) => catalogName(t, catalog)))}</dd>
              </div>
              <div>
                <dt>{t('jobControl.selectedFields')}</dt>
                <dd>{formatList.format(tagging.fields.map((field) => selectedTagFieldLabel(t, field)))}</dd>
              </div>
              <div>
                <dt>{t('detail.matchMode')}</dt>
                <dd>{t(`tagging.matchModes.${tagging.match_mode}`)}</dd>
              </div>
              <div>
                <dt>{t('detail.existingTags')}</dt>
                <dd>{tagging.overwrite ? t('detail.overwritten') : t('detail.fillMissing')}</dd>
              </div>
            </>
          ) : null}
        </dl>

        {job.status === 'failed' ? (
          <Alert color="red" title={t('detail.failureReason')} role="alert" mt="md">
            {job.reason ? reasonLabel(t, job.reason) : null}
          </Alert>
        ) : null}

        {active ? (
          <Stack mt="md"><JobProgress job={job} /></Stack>
        ) : null}

        <dl className={classes.tiles}>
          {job.kind === 'find_duplicates' ? (
            <>
              <CountTile label={t('counts.filesScanned')} value={job.unchanged + job.updated} />
              <CountTile label={t('counts.deleted')} value={job.updated} />
              <CountTile label={t('counts.skipped')} value={job.skipped} />
              <CountTile label={t('counts.readFailed')} value={job.failed} />
            </>
          ) : job.kind === 'scan' ? (
            <>
              <CountTile label={t('counts.filesRead')} value={job.unchanged} />
              <CountTile label={t('counts.readFailed')} value={job.failed} />
            </>
          ) : job.kind === 'archive_tracks' ? (
            <>
              <CountTile label={t('counts.moved')} value={job.updated} />
              <CountTile label={t('counts.unchanged')} value={job.unchanged} />
              <CountTile label={t('counts.albumTracksLeftOut')} value={reasonCounts && (reasonCounts.album_track_excluded ?? 0)} />
              <CountTile label={t('counts.missingTags')} value={job.missing_tags} />
              <CountTile label={t('counts.collisions')} value={reasonCounts && (reasonCounts.destination_exists ?? 0)} />
              <CountTile label={t('counts.errors')} value={job.failed} />
            </>
          ) : job.kind === 'archive_albums' ? (
            <>
              <CountTile label={t('counts.moved')} value={job.updated} />
              <CountTile label={t('counts.unchanged')} value={job.unchanged} />
              <CountTile label={t('counts.partialSelections')} value={reasonCounts && (reasonCounts.album_partial_selection ?? 0)} />
              <CountTile label={t('counts.mixedReleaseTracks')} value={reasonCounts && (reasonCounts.album_mixed_releases ?? 0)} />
              <CountTile label={t('counts.unsafeFolderTracks')} value={reasonCounts && (reasonCounts.album_archive_unsafe ?? 0)} />
              <CountTile label={t('counts.missingTags')} value={job.missing_tags} />
              <CountTile
                label={t('counts.collisions')}
                value={reasonCounts && (reasonCounts.destination_exists ?? 0) + (reasonCounts.album_archive_conflict ?? 0)}
              />
              <CountTile label={t('counts.errors')} value={job.failed} />
            </>
          ) : job.kind === 'group_albums' ? (
            <>
              <CountTile label={t('counts.grouped')} value={job.updated} />
              <CountTile label={t('counts.unchanged')} value={job.unchanged} />
              <CountTile label={t('counts.missingTags')} value={job.missing_tags} />
              <CountTile label={t('counts.collisions')} value={reasonCounts && (reasonCounts.destination_exists ?? 0)} />
              <CountTile label={t('counts.skipped')} value={job.skipped} />
              <CountTile label={t('counts.errors')} value={job.failed} />
            </>
          ) : (
            <>
              <CountTile label={t('counts.updated')} value={job.updated} />
              <CountTile label={t('counts.unchanged')} value={job.unchanged} />
              <CountTile label={t('counts.skipped')} value={job.skipped} />
              <CountTile label={t('counts.failed')} value={job.failed} />
              {job.kind === 'rename' ? <CountTile label={t('counts.missingTags')} value={job.missing_tags} /> : null}
            </>
          )}
        </dl>
      </section>

      <JobStatisticsPanel job={job} />

      {job.kind === 'find_duplicates' ? <DuplicatesPanel job={job} /> : null}

      <FilesPanel job={job} onJobCreated={onJobCreated} onEditFiles={onEditFiles} />
    </Stack>
  );
}
