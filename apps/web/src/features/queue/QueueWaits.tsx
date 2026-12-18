import { ActionIcon, Button, Group, Text } from '@mantine/core';
import { IconChevronDown, IconChevronUp, IconCornerDownRight } from '@tabler/icons-react';
import { useId, useState } from 'react';
import { Trans, useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import type { Job, QueueNode } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { PathSamples, resourceWaitText, retryNoticeText, useProviderName, workWaitText } from '../jobs/JobRunStatus';
import { useCancelQueuedDeletion } from '../jobs/queries';
import { RunStatusBadges } from '../jobs/StatusBadge';
import { libraryHref } from '../shell/FolderTree';
import { blockerRows, type BlockerRow } from './graph';
import { useQueue } from './QueueProvider';
import classes from './QueueWaits.module.css';

const PREVIEW_SIZE = 2;

export function QueueJobLink({ node, onNavigate, reference = false }: { node: QueueNode; onNavigate?: () => void; reference?: boolean }) {
  const { t } = useTranslation();
  const kind = t(node.cleanup_operation ? 'cleanup.manualOperation' : node.deletion ? 'queue.duplicateDeletion' : `jobKind.${node.kind}`);
  const directory = node.listener_directory;
  const listener = node.listener_source_id != null;
  const step = node.step ? t(`jobKind.${node.step.kind}`) : kind;
  const needsReview = node.reminders.needs_review > 0 && (node.state === 'finished' || node.state === 'cancelled');

  return (
    <Link className={classes.link} to={`/jobs/${encodeURIComponent(node.job_id)}`} onClick={onNavigate} title={`${kind} · ${node.id}`}>
      {listener ? (
        <>
          {t('queue.listener.label')}
          {directory != null ? <> · <bdi>{directory === '' ? t('directoryPicker.root') : `/${directory}`}</bdi></> : null}
          {' · '}{step}{' '}
        </>
      ) : reference ? null : <>{kind} </>}
      <code dir="ltr">#{node.id.slice(0, 8)}</code>
      {needsReview ? <> · {t('cleanup.reviewRequired')}</> : null}
    </Link>
  );
}

export function QueuePath({ path, directory, onNavigate }: { path: string; directory?: boolean; onNavigate?: () => void }) {
  const { t } = useTranslation();
  const label = path === '' ? t('directoryPicker.root') : <bdi>/{path}</bdi>;
  return directory || path === ''
    ? <Link className={classes.path} to={libraryHref(path)} onClick={onNavigate}>{label}</Link>
    : <span className={classes.pathText}>{label}</span>;
}

function knownDirectory(path: string, job: Job | undefined): boolean {
  return job !== undefined && [
    job.directory,
    job.archive_music?.albums?.destination,
    job.archive_music?.albums?.additional_directory,
    job.archive_music?.tracks?.destination,
  ].includes(path);
}

interface WaitNote {
  key: string;
  text: string;
  short?: string;
  count: number;
  paths: string[];
}

function useWaitNotes(node: QueueNode | undefined, includeRunWait = false): WaitNote[] {
  const { t, i18n } = useTranslation();
  const format = useFormatters();
  const providerName = useProviderName();
  if (!node) return [];
  const notes: WaitNote[] = [];
  if (includeRunWait && node.retry?.next_at != null) {
    notes.push({ key: 'retry', text: retryNoticeText(t, format, node.retry), count: 0, paths: [] });
  }
  if (includeRunWait && node.wait != null) {
    notes.push({ key: 'resource', text: resourceWaitText(t, format, node.wait), count: 0, paths: [] });
  }
  for (const { provider, count, resume_at, paths } of node.provider_waiting) {
    if (count <= 0) continue;
    const name = providerName(provider);
    notes.push({
      key: provider, count, paths,
      text: t('jobControl.providerWait', { provider: name, count, time: format.dateTime(resume_at) }),
      short: t('queue.rateLimited', { provider: name }),
    });
  }
  if (node.file_waiting > 0) {
    notes.push({
      key: 'busy', count: node.file_waiting, paths: [],
      text: t('jobControl.fileWait', { count: node.file_waiting }),
      short: t('queue.busyFiles', { count: node.file_waiting }),
    });
  }
  for (const wait of node.work_waiting) {
    if (wait.count <= 0) continue;
    notes.push({
      key: wait.reason, count: wait.count,
      paths: wait.paths.map(({ path }) => path),
      text: workWaitText(t, i18n.resolvedLanguage ?? i18n.language, wait),
    });
  }
  return notes;
}

function InlineWaits({ node, includeRunWait = false }: { node: QueueNode; includeRunWait?: boolean }) {
  const notes = useWaitNotes(node, includeRunWait);
  if (notes.length === 0) return null;
  return (
    <ul className={classes.notes}>
      {notes.map(({ key, text, paths, count }) => (
        <li key={key}>
          <span className="live-value">{text}</span>
          <PathSamples paths={paths} count={count} />
        </li>
      ))}
    </ul>
  );
}

function Chain({ rows, onNavigate }: { rows: BlockerRow[]; onNavigate?: () => void }) {
  const { t } = useTranslation();
  const { jobs } = useQueue();
  return (
    <ol className={classes.chain}>
      {rows.map(({ from, edge: { node, scopes }, depth, reference }) => (
        <li key={JSON.stringify([from.id, node.id])} className={classes.chainRow} style={{ marginInlineStart: `${Math.min(depth, 3) * 0.75}rem` }}>
          <IconCornerDownRight className={classes.arrow} size={13} aria-hidden />
          <div className={classes.chainText}>
            <div className={classes.edge}>
              <QueueJobLink node={node} onNavigate={onNavigate} reference={reference} />
              {reference ? <span className="visually-hidden"> {t('queue.sharedBlocker')}</span> : null}
              <span className={classes.scopes} aria-label={t('queue.conflictingPaths')}>
                {scopes.map(({ path, blocking_path }) => (
                  <span key={JSON.stringify([path, blocking_path])}>
                    <QueuePath path={path} directory={knownDirectory(path, jobs.get(from.job_id)) || (path === blocking_path && knownDirectory(path, jobs.get(node.job_id)))} onNavigate={onNavigate} />
                    {path !== blocking_path ? (
                      <> <span aria-hidden>↔</span> <QueuePath path={blocking_path} directory={knownDirectory(blocking_path, jobs.get(node.job_id))} onNavigate={onNavigate} /></>
                    ) : null}
                  </span>
                ))}
              </span>
              {reference ? null : <InlineWaits node={node} includeRunWait />}
            </div>
          </div>
        </li>
      ))}
    </ol>
  );
}

export function QueueWaits({ node, compact = false, onNavigate, className }: { node: QueueNode; compact?: boolean; onNavigate?: () => void; className?: string }) {
  const { t } = useTranslation();
  const { graph } = useQueue();
  const [expanded, setExpanded] = useState(false);
  const contentId = useId();
  const blockers = graph.blockers.get(node.id) ?? [];
  const reviews = node.recovery_conflicts ?? [];
  const own = useWaitNotes(node);
  const inherited = useWaitNotes(graph.upstreamWait.get(node.id), true);
  const primary = own[0] ?? inherited[0];
  const count = blockers.length;
  const direct = blockers[0]?.node;
  const preview = !compact && count > 0 ? blockerRows(graph, node, PREVIEW_SIZE + 1) : [];
  const expandable = compact ? count > 0 || own.length > 1 || Boolean(own[0]?.paths.length) : preview.length > PREVIEW_SIZE;
  const rows = expanded ? blockerRows(graph, node) : preview.slice(0, PREVIEW_SIZE);
  const chainLabel = t('queue.waitChain');

  if (count === 0 && own.length === 0 && reviews.length === 0) return null;

  const note = primary ? <span className={`${classes.ellipsis} live-value`} title={primary.text}>{primary.short ?? primary.text}</span> : null;
  const toggle = expandable ? (
    <ActionIcon
      className={classes.toggle}
      variant="subtle"
      color="gray"
      size={compact ? 'xs' : 'sm'}
      aria-controls={contentId}
      aria-expanded={expanded}
      aria-label={count > 0 ? chainLabel : t('inspector.details')}
      onClick={() => setExpanded(!expanded)}
    >
      {expanded ? <IconChevronUp size={13} aria-hidden /> : <IconChevronDown size={13} aria-hidden />}
    </ActionIcon>
  ) : null;

  return (
    <div className={[classes.waits, className].filter(Boolean).join(' ')} data-compact={compact || undefined}>
      {compact ? (
        <>
          <div className={classes.summary}>
            {count === 1 && direct && !expanded ? (
              <span className={direct.listener_source_id != null ? classes.listenerSummary : classes.ellipsis}>
                <Trans i18nKey="queue.waitingForJob" components={{ job: <QueueJobLink node={direct} onNavigate={onNavigate} /> }} />
              </span>
            ) : count > 0 ? <span className="live-value">{t('queue.blockedBy', { count })}</span> : note}
            {toggle}
          </div>
          {!expanded && count > 0 ? note : null}
        </>
      ) : (
        <>
          {own.length > 0 ? <InlineWaits node={node} /> : null}
          {count > 0 ? <div className={classes.summary}><span className="live-value">{t('queue.blockedBy', { count })}</span>{toggle}</div> : null}
        </>
      )}
      {reviews.length > 0 ? (
        <ul className={classes.notes}>
          {reviews.map(({ id, path, blocking_path }, index) => {
            const review = graph.byId.get(id);
            return (
              <li key={JSON.stringify([id, path, blocking_path, index])}>
                {review ? <QueueJobLink node={review} onNavigate={onNavigate} /> : <code>#{id.slice(0, 8)}</code>}
                {' · '}<QueuePath path={blocking_path} onNavigate={onNavigate} />
              </li>
            );
          })}
        </ul>
      ) : null}
      {rows.length > 0 || expandable ? (
        <section id={contentId} aria-label={count > 0 ? chainLabel : t('inspector.details')} hidden={rows.length === 0 && !expanded}>
          {compact && expanded && own.length > 0 ? <InlineWaits node={node} /> : null}
          {rows.length > 0 ? <Chain rows={rows} onNavigate={onNavigate} /> : null}
        </section>
      ) : null}
    </div>
  );
}

export function JobQueueDetails({ jobId }: { jobId: string }) {
  const { t } = useTranslation();
  const { graph } = useQueue();
  return (graph.byJob.get(jobId) ?? []).filter((node) => !node.cleanup_operation).map((node) => node.deletion ? (
    <section key={node.id} className={classes.deletion}>
      <Group justify="space-between">
        <Group gap="xs">
          <Text size="sm" fw={500}>{t('queue.duplicateDeletion')}</Text>
          <RunStatusBadges run={node} compact />
        </Group>
        <CancelDeletionButton node={node} />
      </Group>
      <QueueWaits node={node} />
    </section>
  ) : <QueueWaits key={node.id} node={node} />);
}

export function CancelDeletionButton({ node }: { node: QueueNode }) {
  const { t } = useTranslation();
  const cancel = useCancelQueuedDeletion(node.id);
  return (
    <>
      {node.state === 'queued' ? (
        <Button variant="subtle" color="red" size="compact-xs" loading={cancel.pending} onClick={() => cancel.mutate()}>
          {t('queue.cancelJob', { kind: t('queue.duplicateDeletion') })}
        </Button>
      ) : null}
      {cancel.isError ? <Text c="red" size="xs" role="alert">{t('jobControl.cancelFailed')}</Text> : null}
    </>
  );
}
