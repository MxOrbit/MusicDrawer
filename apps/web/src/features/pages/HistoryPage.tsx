import { Alert, Button, Group, Loader, NativeSelect, Text } from '@mantine/core';
import { IconChevronRight } from '@tabler/icons-react';
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { isJobActive, processedCount, type Job, type JobKind, type JobStatus, type JobTrigger } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { useJobHistory, useJobs } from '../jobs/queries';
import { StatusBadge } from '../jobs/StatusBadge';
import { JobStateLine } from '../queue/JobStateLine';
import { orderQueue } from '../queue/order';
import { ResumeButton } from '../queue/ResumeButton';
import { TriggerChip } from '../queue/TriggerChip';
import classes from './Page.module.css';

const KINDS: readonly JobKind[] = ['scan', 'tag', 'rename', 'find_duplicates', 'archive_tracks', 'group_albums', 'archive_albums', 'refine'];
const STATUSES: readonly JobStatus[] = ['waiting_for_writes', 'queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted'];
const TRIGGERS: readonly JobTrigger[] = ['manual', 'automatic', 'watch'];

function JobTable({ jobs, label }: { jobs: readonly Job[]; label: string }) {
  const { t } = useTranslation();
  const format = useFormatters();
  return (
    <table className={classes.table} aria-label={label}>
      <thead>
        <tr>
          <th scope="col">{t('history.kind')}</th>
          <th scope="col">{t('history.status')}</th>
          <th scope="col">{t('history.trigger')}</th>
          <th scope="col">{t('history.folder')}</th>
          <th scope="col">{t('history.started')}</th>
          <th scope="col">{t('history.progress')}</th>
        </tr>
      </thead>
      <tbody>
        {jobs.map((job) => (
          <tr key={job.id}>
            <td className={classes.nameCell}>
              <Link className={classes.jobLink} to={`/jobs/${encodeURIComponent(job.id)}`}>
                {t(`jobKind.${job.kind}`)}
                <IconChevronRight size={14} aria-hidden />
              </Link>
            </td>
            <td className={classes.badgeCell}><StatusBadge status={job.status} /></td>
            <td className={classes.badgeCell}><TriggerChip job={job} /></td>
            <td className={classes.mono}>{job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`}</td>
            <td>{format.dateTime(job.created_at)}</td>
            <td className={classes.progressCell}>
              <div className={classes.historyProgress}>
                <div className={classes.progressText}>
                  {job.status === 'cancelled' || job.status === 'interrupted' ? (
                    <Text size="xs">{t('detail.processedSoFar', { count: processedCount(job) })}</Text>
                  ) : null}
                  <JobStateLine job={job} compact />
                </div>
                <ResumeButton job={job} compact />
              </div>
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** Every job the server keeps. Running and collecting jobs stay pinned on top. */
export function HistoryPage() {
  const { t } = useTranslation();
  const live = useJobs();
  const history = useJobHistory(true);
  const [kind, setKind] = useState('');
  const [status, setStatus] = useState('');
  const [trigger, setTrigger] = useState('');
  const matches = (job: Job) => (kind === '' || job.kind === kind) && (status === '' || job.status === status) && (trigger === '' || job.trigger === trigger);

  const pinned = useMemo(() => orderQueue(live.data ?? [], 0).filter(matches), [live.data, kind, status, trigger]);
  const pinnedIds = new Set(pinned.map((job) => job.id));
  const finished = useMemo(
    () => (history.data?.pages.flat() ?? []).filter((job) => !isJobActive(job) && !pinnedIds.has(job.id) && matches(job)),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [history.data, kind, status, trigger, pinned],
  );

  return (
    <div className={classes.page}>
      <div className={classes.header}>
        <h2 className={classes.title}>{t('history.heading')}</h2>
        <div className={classes.actions}>
          <NativeSelect size="xs" aria-label={t('history.kind')} value={kind} onChange={(event) => setKind(event.currentTarget.value)}
            data={[{ value: '', label: t('history.allKinds') }, ...KINDS.map((value) => ({ value, label: t(`jobKind.${value}`) }))]} />
          <NativeSelect size="xs" aria-label={t('history.status')} value={status} onChange={(event) => setStatus(event.currentTarget.value)}
            data={[{ value: '', label: t('history.allStatuses') }, ...STATUSES.map((value) => ({ value, label: t(`jobStatus.${value}`) }))]} />
          <NativeSelect size="xs" aria-label={t('history.trigger')} value={trigger} onChange={(event) => setTrigger(event.currentTarget.value)}
            data={[{ value: '', label: t('history.allTriggers') }, ...TRIGGERS.map((value) => ({ value, label: t(`trigger.${value}`) }))]} />
        </div>
      </div>

      {history.isError ? (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('recent.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void history.refetch()}>{t('recent.retry')}</Button>
          </Group>
        </Alert>
      ) : null}
      {history.isPending ? <Group justify="center" p="md" role="status" aria-label={t('jobControl.loading')}><Loader size="sm" /></Group> : null}

      {pinned.length > 0 ? (
        <>
          <h3 className={classes.section}>{t('history.active')}</h3>
          <JobTable jobs={pinned} label={t('history.active')} />
        </>
      ) : null}
      {finished.length > 0 ? (
        <>
          <h3 className={classes.section}>{t('history.finished')}</h3>
          <JobTable jobs={finished} label={t('history.finished')} />
        </>
      ) : null}
      {history.isSuccess && pinned.length === 0 && finished.length === 0 ? (
        <div className={classes.empty}><Text fw={500}>{t('history.empty')}</Text></div>
      ) : null}
      {history.hasNextPage ? (
        <Group justify="center">
          <Button variant="default" loading={history.isFetchingNextPage} onClick={() => void history.fetchNextPage()}>{t('files.loadMore')}</Button>
        </Group>
      ) : null}
    </div>
  );
}
