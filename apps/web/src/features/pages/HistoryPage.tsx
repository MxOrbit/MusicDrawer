import { Alert, Button, Group, Loader, NativeSelect, Text } from '@mantine/core';
import { IconChevronRight } from '@tabler/icons-react';
import { useId, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { isJobActive, isMainQueueNode, type Job, type JobKind, type JobResult, type JobRun, type JobState, type JobTrigger, type QueueNode } from '../../api/types';
import { MotionFade } from '../../app/MotionFade';
import { useFormatters } from '../../i18n/format';
import { jobScopeLabel, runResultLabel } from '../jobs/labels';
import { useJobHistory } from '../jobs/queries';
import { RunStatusBadges } from '../jobs/StatusBadge';
import { JobStateLine } from '../queue/JobStateLine';
import { ListenerQueueRow } from '../queue/ListenerQueueRow';
import { isListenerJob } from '../queue/listenerQueue';
import { useQueue } from '../queue/QueueProvider';
import { CancelDeletionButton, QueueWaits } from '../queue/QueueWaits';
import { ResumeButton } from '../queue/ResumeButton';
import { TriggerChip } from '../queue/TriggerChip';
import historyClasses from './HistoryPage.module.css';
import classes from './Page.module.css';

const KINDS: readonly JobKind[] = ['scan', 'tag', 'archive_music', 'find_duplicates', 'cleanup_scan', 'library_delete', 'refine', 'workflow'];
const STATES: readonly JobState[] = ['queued', 'running', 'waiting', 'recovering', 'finished', 'cancelled'];
const RESULTS: readonly JobResult[] = ['succeeded', 'partially_failed', 'failed', 'partially_completed'];
const TRIGGERS = ['manual', 'automatic', 'scan_added', 'filesystem'] as const;

type HistoryRow = { node: QueueNode; job?: Job } | { node?: undefined; job: Job };

function JobTable({ rows, label }: { rows: HistoryRow[]; label: string }) {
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
        {rows.map(({ node, job }) => {
          const id = node === undefined ? job.id : node.job_id;
          const kind = node === undefined ? job.kind : node.kind;
          const run = node === undefined ? job : node;
          return (
            <tr key={node?.id ?? id}>
              <td className={classes.nameCell}>
                <Link className={classes.jobLink} to={`/jobs/${encodeURIComponent(id)}`}>
                  {t(node?.deletion ? 'queue.duplicateDeletion' : `jobKind.${kind}`)}
                  <IconChevronRight size={14} aria-hidden />
                </Link>
              </td>
              <td className={historyClasses.runStatus}><RunStatusBadges run={run} compact /></td>
              <td className={classes.badgeCell}>{job && !node?.deletion ? <TriggerChip job={job} /> : null}</td>
              <td className={classes.mono}>{job ? jobScopeLabel(t, job) : null}</td>
              <td>{job && !node?.deletion ? format.dateTime(job.created_at) : null}</td>
              <td className={classes.progressCell}>
                <div className={classes.historyProgress}>
                  <div className={classes.progressText}>
                    {node ? <JobStateLine node={node} job={node.deletion ? undefined : job} compact /> : <JobStateLine job={job} compact />}
                    {node ? <QueueWaits node={node} compact /> : null}
                  </div>
                  {node?.deletion ? <CancelDeletionButton node={node} /> : null}
                  {job && !node ? <ResumeButton job={job} compact /> : null}
                </div>
              </td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}

export function HistoryPage() {
  const { t } = useTranslation();
  const { graph, jobs, entries, error, pending, refresh } = useQueue();
  const history = useJobHistory(true);
  const activeHeadingId = useId();
  const [kind, setKind] = useState<JobKind | ''>('');
  const [state, setState] = useState('');
  const [result, setResult] = useState('');
  const [trigger, setTrigger] = useState('');
  const matches = (run: Pick<JobRun, 'state' | 'result'> & { kind: JobKind }, triggerValue: JobTrigger | 'scan_added' | 'filesystem' | undefined) =>
    KINDS.includes(run.kind) && (kind === '' || run.kind === kind)
    && (state === '' || run.state === state) && (result === '' || run.result === result)
    && (trigger === '' || triggerValue === trigger);
  const listeners = entries.flatMap((entry) => {
    if (entry.kind !== 'listener' || !entry.listener.active) return [];
    const { batch, node } = entry.listener;
    const cleanup = entry.listener.cleanup.filter((operation) => matches(operation, 'manual'));
    const listenerTrigger = batch?.job.origin?.trigger;
    const showBatch = batch && isJobActive(node ?? batch.job) && matches(node ?? batch.job,
      listenerTrigger === 'filesystem' || listenerTrigger === 'scan_added' ? listenerTrigger : undefined);
    if (!showBatch && cleanup.length === 0) return [];
    return [{ ...entry.listener, cleanup, batch: showBatch ? batch : null, node: showBatch ? node : undefined }];
  });
  const pinned = entries.flatMap((entry) => entry.kind === 'job' ? [entry.node] : [])
    .filter((node) => !node.cleanup_operation)
    .map((node) => ({ node, job: jobs.get(node.job_id) }))
    .filter(({ node, job }) => matches(node, node.deletion ? undefined : job?.trigger));
  const finished = (history.data?.pages.flat() ?? [])
    .filter((job) => !isListenerJob(job) && !isJobActive(job) && !graph.byJob.get(job.id)?.some(isMainQueueNode) && matches(job, job.trigger))
    .map((job) => ({ job }));

  return (
    <div className={classes.page}>
      <div className={classes.header}>
        <h2 className={classes.title} tabIndex={-1}>{t('history.heading')}</h2>
        <div className={classes.actions}>
          <NativeSelect size="xs" aria-label={t('history.kind')} value={kind} onChange={(event) => setKind(event.currentTarget.value as JobKind | '')}
            data={[{ value: '', label: t('history.allKinds') }, ...KINDS.map((value) => ({ value, label: t(`jobKind.${value}`) }))]} />
          <NativeSelect size="xs" aria-label={t('history.status')} value={state} onChange={(event) => setState(event.currentTarget.value)}
            data={[{ value: '', label: t('history.allStatuses') }, ...STATES.map((value) => ({ value, label: t(`jobStatus.${value}`) }))]} />
          <NativeSelect size="xs" aria-label={t('history.result')} value={result} onChange={(event) => setResult(event.currentTarget.value)}
            data={[{ value: '', label: t('history.allResults') }, ...RESULTS.map((value) => ({ value, label: runResultLabel(t, value, kind) }))]} />
          <NativeSelect size="xs" aria-label={t('history.trigger')} value={trigger} onChange={(event) => setTrigger(event.currentTarget.value)}
            data={[{ value: '', label: t('history.allTriggers') }, ...TRIGGERS.map((value) => ({
              value, label: value === 'scan_added' || value === 'filesystem' ? t(`origin.trigger.${value}`) : t(`trigger.${value}`),
            }))]} />
        </div>
      </div>

      {error ? (
        <MotionFade>
          <Alert color="red" role="alert">
            {t('queue.loadFailed')}{' '}
            <Button size="compact-sm" variant="default" onClick={refresh}>{t('recent.retry')}</Button>
          </Alert>
        </MotionFade>
      ) : null}
      {history.isError ? (
        <MotionFade>
          <Alert color="red" role="alert">
            <Group justify="space-between">
              <Text size="sm">{t('recent.loadFailed')}</Text>
              <Button size="compact-sm" variant="default" onClick={() => void history.refetch()}>{t('recent.retry')}</Button>
            </Group>
          </Alert>
        </MotionFade>
      ) : null}
      {history.isPending ? (
        <MotionFade><Group justify="center" p="md" role="status" aria-label={t('jobControl.loading')}><Loader size="sm" /></Group></MotionFade>
      ) : null}

      {listeners.length > 0 || pinned.length > 0 ? (
        <section aria-labelledby={activeHeadingId} className={historyClasses.active}>
          <h3 id={activeHeadingId} className={classes.section} tabIndex={-1}>{t('history.active')}</h3>
          {listeners.length > 0 ? (
            <ul className={historyClasses.listeners}>
              {listeners.map((listener) => <ListenerQueueRow key={listener.directory} item={listener} />)}
            </ul>
          ) : null}
          {pinned.length > 0 ? <JobTable rows={pinned} label={t('history.active')} /> : null}
        </section>
      ) : null}
      {finished.length > 0 ? (
        <>
          <h3 className={classes.section}>{t('history.finished')}</h3>
          <JobTable rows={finished} label={t('history.finished')} />
        </>
      ) : null}
      {history.isSuccess && !pending && !error && listeners.length === 0 && pinned.length === 0 && finished.length === 0 ? (
        <MotionFade className={classes.empty}><Text fw={500}>{t('history.empty')}</Text></MotionFade>
      ) : null}
      {history.hasNextPage ? (
        <Group justify="center">
          <Button variant="default" loading={history.isFetchingNextPage} onClick={() => void history.fetchNextPage()}>{t('files.loadMore')}</Button>
        </Group>
      ) : null}
    </div>
  );
}
