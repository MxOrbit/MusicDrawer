import { Alert, Button, Group, Loader, SegmentedControl, Text } from '@mantine/core';
import { IconArrowLeft, IconInfoCircle, IconTag } from '@tabler/icons-react';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link, useParams } from 'react-router';
import { ApiError } from '../../api/errors';
import { isJobActive, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { jobView, useViewState } from '../console/viewStore';
import { DuplicatesPanel } from '../duplicates/DuplicatesPanel';
import { FileBrowser } from '../files/FileBrowser';
import { jobFileKeys } from '../files/queries';
import { JobCancelButton, JobWaits } from '../jobs/JobRunStatus';
import { JobStream } from '../jobs/JobStreams';
import { errorLabel, reasonLabel } from '../jobs/labels';
import { OutcomeFilter } from '../jobs/OutcomeFilter';
import { useJob, useJobStats, useReasonCounts } from '../jobs/queries';
import { StatusBadge } from '../jobs/StatusBadge';
import { JobStateLine } from '../queue/JobStateLine';
import { ResumeButton } from '../queue/ResumeButton';
import { TriggerChip } from '../queue/TriggerChip';
import { useShell } from '../shell/ShellContext';
import { useQueryClient } from '@tanstack/react-query';
import classes from './Page.module.css';

/** The results of one job, in the same list frame as the library. */
export function JobPage() {
  const { t } = useTranslation();
  const { id = '' } = useParams();
  const job = useJob(id);

  if (job.data !== undefined) {
    return <JobResults key={job.data.id} job={job.data} />;
  }
  if (job.isError) {
    const notFound = job.error instanceof ApiError && job.error.status === 404;
    return (
      <div className={classes.page}>
        <Link className={classes.back} to="/" aria-label={t('library.backLabel')}><IconArrowLeft size={14} aria-hidden />{t('library.back')}</Link>
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{notFound ? t('detail.notFound') : job.error instanceof ApiError ? errorLabel(t, job.error) : t('detail.loadFailed')}</Text>
            {notFound ? null : <Button size="compact-sm" variant="default" onClick={() => void job.refetch()}>{t('detail.retry')}</Button>}
          </Group>
        </Alert>
      </div>
    );
  }
  return (
    <div className={classes.page}>
      <Group justify="center" p="xl" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group>
    </div>
  );
}

function JobResults({ job }: { job: Job }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const queryClient = useQueryClient();
  const { open } = useShell();
  const view = jobView(job.id);
  const [state, update] = useViewState(view);
  const [duplicatesView, setDuplicatesView] = useState<'groups' | 'files'>('groups');
  const stats = useJobStats(job, isJobActive(job));
  const reasonCounts = useReasonCounts(job, true).data;
  // Only files recorded with exactly the reason "missing tags". Partial tagging results are not part of it.
  const missingTags = reasonCounts === undefined ? (isJobActive(job) ? 0 : undefined) : (reasonCounts.missing_tags ?? 0);
  const active = isJobActive(job);
  const folder = job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`;

  // New results arrive with the job's revision, even when no count changes.
  const seen = useRef(job.revision);
  useEffect(() => {
    if (seen.current !== job.revision) {
      seen.current = job.revision;
      void queryClient.invalidateQueries({ queryKey: jobFileKeys.all(job.id) });
    }
  }, [job.revision, job.id, queryClient]);

  const completedWithMissing = job.status === 'completed' && (missingTags ?? 0) > 0 && (job.kind === 'rename' || job.kind === 'archive_tracks' || job.kind === 'group_albums' || job.kind === 'archive_albums');

  return (
    <div className={classes.page}>
      {active ? <JobStream jobId={job.id} /> : null}
      <div className={classes.header}>
        <div className={classes.jobTitle}>
          <Link className={classes.back} to="/" aria-label={t('library.backLabel')}><IconArrowLeft size={14} aria-hidden />{t('library.back')}</Link>
          <h2 className={classes.title}>{t(`jobKind.${job.kind}`)}</h2>
          <StatusBadge status={job.status} />
          <TriggerChip job={job} />
          <span className={classes.meta}>{folder} · {format.dateTime(job.created_at)}</span>
        </div>
        <div className={classes.actions}>
          <JobCancelButton job={job} />
          <ResumeButton job={job} />
          {job.kind === 'scan' && !active && !job.can_resume ? (
            <Button
              variant="default"
              size="compact-sm"
              onClick={() => open({ mode: 'action', kind: 'scan', target: { kind: 'folder', directory: job.directory } })}
            >
              {t('jobState.scanAgain', { folder: folder })}
            </Button>
          ) : null}
          <Button variant="default" size="compact-sm" leftSection={<IconInfoCircle size={14} aria-hidden />} onClick={() => open({ mode: 'job', jobId: job.id })}>
            {t('inspector.details')}
          </Button>
        </div>
      </div>

      <JobStateLine job={job} />
      {job.status === 'failed' ? (
        <Alert color="red" title={t('detail.failureReason')} role="alert">{job.reason ? reasonLabel(t, job.reason) : null}</Alert>
      ) : null}
      {active && stats.data ? <JobWaits stats={stats.data} compact /> : null}

      {job.kind === 'find_duplicates' ? (
        <SegmentedControl
          size="xs"
          value={duplicatesView}
          onChange={(next) => setDuplicatesView(next as 'groups' | 'files')}
          aria-label={t('inspector.duplicatesView')}
          data={[{ value: 'groups', label: t('inspector.groups') }, { value: 'files', label: t('inspector.files') }]}
        />
      ) : null}
      {job.kind === 'find_duplicates' && duplicatesView === 'groups' ? <DuplicatesPanel job={job} /> : (
        <FileBrowser
          view={view}
          source={{ kind: 'job', jobId: job.id }}
          job={job}
          searchLabel={t('files.search')}
          outcomeControl={<OutcomeFilter job={job} value={state.outcome} missingTags={missingTags} onChange={(outcome) => update({ outcome })} />}
          summary={completedWithMissing ? (
            <Button
              size="compact-sm"
              variant="light"
              leftSection={<IconTag size={14} aria-hidden />}
              onClick={() => open({ mode: 'action', kind: 'tag', target: { kind: 'missing_tags', job, count: missingTags ?? 0 } })}
            >
              {t('tagging.tagMissingCount', { count: missingTags ?? 0 })}
            </Button>
          ) : undefined}
          emptyState={
            <div className={classes.empty}>
              <Text fw={500}>{active ? t('fileList.resultsAppear') : t('fileList.noResults')}</Text>
            </div>
          }
        />
      )}
    </div>
  );
}
