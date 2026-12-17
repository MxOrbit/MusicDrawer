import { Alert, Anchor, Badge, Button, Group, Loader, Stack, Text, Title } from '@mantine/core';
import { IconFolder, IconPlus } from '@tabler/icons-react';
import { useState } from 'react';
import { Link, useLocation, useSearchParams } from 'react-router';
import { useTranslation } from 'react-i18next';
import { isJobActive, type AutomationPlan, type Job, type ListenerView, type PlanTrigger, type Schedule, type Source, type SourceView } from '../../api/types';
import { RunWaitNotice } from '../jobs/JobRunStatus';
import { runStatusLabel } from '../jobs/labels';
import { RunProgress } from '../jobs/RunProgress';
import { RunStatusBadges } from '../jobs/StatusBadge';
import { useListeners } from '../listeners/useListeners';
import { JobStateLine } from '../queue/JobStateLine';
import { AffectedRunsNotice, type AutomationNotice } from './AffectedRunsNotice';
import { FileTriggerSummary } from './FileTriggerSummary';
import { FolderScope } from './FolderScope';
import { DEFAULT_GRACE_SECONDS, pauseReason, taskKind } from './form';
import { sourceFolderLabel } from './labels';
import { PlanEditor } from './PlanEditor';
import { useSchedulePreview, useSources } from './queries';
import { findPlan, planHref, type PlanLocation } from './reference';
import { ScheduleDescription } from './ScheduleDescription';
import { NextRunTime } from './ScheduleFields';
import { DeleteSourceModal, SourceFormModal } from './SourceFormModal';
import classes from './SourcesPanel.module.css';

type Dialog = { kind: 'folder'; source?: Source } | { kind: 'plan' | 'delete'; source: Source };

export function SourcesPanel({ onJobStarted }: { onJobStarted: (job: Job) => void }) {
  const { t } = useTranslation();
  const sources = useSources();
  const listeners = useListeners();
  const [params, setParams] = useSearchParams();
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [notice, setNotice] = useState<AutomationNotice | null>(null);

  const directory = params.get('directory');
  const planId = params.get('plan');
  const location = directory !== null && planId !== null ? {
    directory, plan_id: planId, step_id: params.get('step') ?? undefined,
  } : undefined;

  function closeLinked() {
    const next = new URLSearchParams(params);
    for (const key of ['directory', 'plan', 'step']) next.delete(key);
    setParams(next, { replace: true, preventScrollReset: true });
  }

  function finish(result: AutomationNotice) {
    setDialog(null);
    if (location) closeLinked();
    setNotice(result);
  }

  const entries = [...(sources.data ?? [])].sort((left, right) => left.config.directory.localeCompare(right.config.directory));
  const listenersBySource = new Map(listeners.data?.map((listener) => [listener.source_id, listener]));
  const configured = new Set(entries.map((source) => source.id));
  const retained = sources.isSuccess
    ? listeners.data?.filter((listener) => listener.latest && !configured.has(listener.source_id)) ?? []
    : [];

  return (
    <section aria-labelledby="sources-heading" className={classes.panel}>
      <Stack gap="md">
        <Group justify="space-between" align="center">
          <Title order={2} size="h4" id="sources-heading">{t('nav.sources')}</Title>
          <Button aria-haspopup="dialog" disabled={sources.data === undefined} leftSection={<IconPlus size={17} />}
            onClick={() => setDialog({ kind: 'folder' })}>{t('folderAutomation.addTitle')}</Button>
        </Group>
        {notice ? <AffectedRunsNotice notice={notice} onClose={() => setNotice(null)} /> : null}
        {sources.isPending ? <Group justify="center" p="md"><Loader size="sm" role="status" aria-label={t('rules.directories')} /></Group> : null}
        {sources.isError ? (
          <Alert color="red" role="alert">
            <Group justify="space-between">
              <Text size="sm">{t('sources.loadFailed')}</Text>
              <Button size="compact-sm" variant="default" loading={sources.isFetching} onClick={() => void sources.refetch()}>{t('sources.retry')}</Button>
            </Group>
          </Alert>
        ) : null}
        {sources.isSuccess && entries.length === 0 && retained.length === 0 ? <Text c="var(--md-ink-muted)" size="sm">{t('folderAutomation.empty')}</Text> : null}
        {entries.length > 0 ? (
          <ul className={classes.directoryList} role="list" aria-label={t('rules.directories')}>
            {entries.map((source) => <DirectoryCard key={source.id} source={source} sources={entries}
              listener={listenersBySource.get(source.id)} listenerUnavailable={listeners.isError && !listeners.data}
              onSettings={() => setDialog({ kind: 'folder', source })}
              onAddPlan={() => setDialog({ kind: 'plan', source })}
              onDelete={() => setDialog({ kind: 'delete', source })} />)}
          </ul>
        ) : null}
        {retained.length > 0 ? (
          <Stack gap="xs">
            <Title order={3} size="h5">{t('listenerDetail.title')}</Title>
            {retained.map((listener) => (
              <Anchor key={listener.source_id} component={Link} to={`/automation/listeners/${encodeURIComponent(listener.source_id)}`}
                size="sm" style={{ overflowWrap: 'anywhere' }}>
                <bdi>{sourceFolderLabel(t, listener.directory)}</bdi> · {listener.latest?.job.origin?.plan_name} · {t('sources.listener.history')}
              </Anchor>
            ))}
          </Stack>
        ) : null}
      </Stack>
      {dialog?.kind === 'folder' ? <SourceFormModal source={dialog.source} sources={entries}
        onClose={() => setDialog(null)} onSaved={finish} /> : null}
      {dialog?.kind === 'delete' ? <DeleteSourceModal source={dialog.source} onClose={() => setDialog(null)} onSaved={finish} /> : null}
      {dialog?.kind === 'plan' ? <PlanEditor source={dialog.source} currentSource={entries.find(({ id }) => id === dialog.source.id)}
        onClose={() => setDialog(null)} onSaved={finish} onJobStarted={onJobStarted} /> : null}
      {location && sources.data ? <LinkedPlanEditor key={JSON.stringify([directory, planId])} location={location} sources={sources.data}
        onClose={closeLinked} onSaved={finish} onJobStarted={onJobStarted} /> : null}
    </section>
  );
}

function LinkedPlanEditor({ location, sources, onClose, onSaved, onJobStarted }: {
  location: PlanLocation;
  sources: readonly SourceView[];
  onClose: () => void;
  onSaved: (notice: AutomationNotice) => void;
  onJobStarted: (job: Job) => void;
}) {
  const { t } = useTranslation();
  const { key } = useLocation();
  const { source, plan, stepIndex } = findPlan(sources, location);
  const targetExists = location.step_id === undefined || stepIndex >= 0;
  const [opened, setOpened] = useState(() => source && plan && targetExists ? { source, plan } : null);
  if (!opened && source && plan && targetExists) setOpened({ source, plan });

  if (!opened) {
    return <Alert color="yellow" role="alert" withCloseButton closeButtonLabel={t('rules.dismiss')} onClose={onClose} className={classes.notice}>
      {t('plans.missingReference')}
    </Alert>;
  }

  return <PlanEditor source={opened.source} currentSource={source} original={opened.plan}
    focusStepId={location.step_id} focusKey={key} onClose={onClose} onSaved={onSaved} onJobStarted={onJobStarted} />;
}

function DirectoryCard({ source, sources, listener, listenerUnavailable, onSettings, onAddPlan, onDelete }: {
  source: SourceView;
  sources: readonly SourceView[];
  listener?: ListenerView;
  listenerUnavailable: boolean;
  onSettings: () => void;
  onAddPlan: () => void;
  onDelete: () => void;
}) {
  const { t } = useTranslation();
  const { directory, enabled, grace_seconds, ignore, plans = [] } = source.config;
  const titleId = `automation-folder-${source.id}`;
  const reason = pauseReason(enabled);

  return (
    <li className={classes.directory} id={titleId}>
      <Stack gap="sm">
        <Group justify="space-between" align="flex-start">
          <Group gap="xs" className={classes.directoryHeading} wrap="nowrap" align="flex-start">
            <IconFolder className={classes.folderIcon} size={21} aria-hidden />
            <div>
              <Title order={3} size="h5" id={`${titleId}-name`} className={classes.path}><bdi>{sourceFolderLabel(t, directory)}</bdi></Title>
              <Text size="xs" c="var(--md-ink-muted)">{t('folderAutomation.graceSummary', { seconds: grace_seconds ?? DEFAULT_GRACE_SECONDS })}</Text>
            </div>
          </Group>
          <Badge color={reason ? 'gray' : 'teal'} variant="light">{t(`sources.status.${reason ?? 'enabled'}`)}</Badge>
        </Group>
        <FolderScope directory={directory} sources={sources} folderHref={({ id }) => `#automation-folder-${id}`} />
        {ignore?.length ? <div>
          <Text size="xs" fw={600}>{t('folderAutomation.ignore')}</Text>
          <Text size="xs" className={classes.path}><bdi>{ignore.join(' · ')}</bdi></Text>
        </div> : null}
        {listener ? <DirectoryListener listener={listener} headingId={`${titleId}-name`} /> : null}
        {listenerUnavailable && plans.some((plan) => plan.triggers?.some(({ event, files }) => event === 'scan_added' || files))
          ? <Text size="sm" c="var(--md-ink-muted)">{t('sources.listener.unavailable')}</Text> : null}
        {plans.length > 0 ? (
          <ul className={classes.planList} role="list" aria-label={sourceFolderLabel(t, directory)}>
            {plans.map((plan) => <PlanSummary key={plan.id} source={source} plan={plan} />)}
          </ul>
        ) : <Text size="sm" c="var(--md-ink-muted)">{t('plans.empty')}</Text>}
        <Group gap="xs" className={classes.directoryActions}>
          <Button size="compact-sm" variant="light" aria-haspopup="dialog" aria-describedby={`${titleId}-name`}
            onClick={onAddPlan} leftSection={<IconPlus size={15} />}>{t('plans.add')}</Button>
          <Button size="compact-sm" variant="default" aria-haspopup="dialog" aria-describedby={`${titleId}-name`}
            onClick={onSettings}>{t('folderAutomation.editTitle')}</Button>
          <Button size="compact-sm" variant="subtle" color="red" aria-haspopup="dialog" aria-describedby={`${titleId}-name`}
            onClick={onDelete}>{t('folderAutomation.removeTitle')}</Button>
        </Group>
      </Stack>
    </li>
  );
}

function DirectoryListener({ listener, headingId }: { listener: ListenerView; headingId: string }) {
  const { t } = useTranslation();
  const { source_id, scan_enabled, files_enabled, incident, current, backlog, latest } = listener;
  const issue = incident && (scan_enabled || files_enabled);
  const batch = current ?? latest;

  return (
    <Stack gap={4} className={classes.listener}>
      <Group gap="xs" justify="space-between" align="flex-start">
        <Group gap={6}>
          <ListenerSourceStatus label={t('fileEvents.listener.scan')} enabled={scan_enabled} issue={Boolean(incident && !files_enabled)} />
          <ListenerSourceStatus label={t('fileEvents.title')} enabled={files_enabled} issue={Boolean(incident)} />
          <Text ff="monospace" size="xs" c="var(--md-ink-muted)">{t('sources.listener.backlog', { count: backlog })}</Text>
        </Group>
        <Anchor component={Link} to={`/automation/listeners/${encodeURIComponent(source_id)}`} size="sm" aria-describedby={headingId}>
          {t('sources.listener.history')}
        </Anchor>
      </Group>
      {issue ? <Text size="sm"><bdi>{incident.message}</bdi></Text> : null}
      {batch ? <>
        <Anchor component={Link} to={`/jobs/${encodeURIComponent(batch.job.id)}`} size="sm" w="fit-content" aria-describedby={headingId}>
          {t(current ? 'sources.listener.currentBatch' : 'sources.listener.latestBatch', { status: runStatusLabel(t, batch.job) })}
        </Anchor>
        <JobStateLine job={batch.job} compact />
      </> : null}
    </Stack>
  );
}

function ListenerSourceStatus({ label, enabled, issue }: { label: string; enabled: boolean; issue: boolean }) {
  const { t } = useTranslation();
  const state = !enabled ? 'inactive' : issue ? 'issue' : 'ready';
  const color = !enabled ? 'gray' : issue ? 'yellow' : 'teal';
  return (
    <Badge color={color} variant="light" classNames={{ root: classes.listenerBadge, label: classes.listenerBadgeLabel }}>
      {t('fileEvents.listener.sourceStatus', { source: label, status: t(`fileEvents.listener.${state}`) })}
    </Badge>
  );
}

function PlanSummary({ source, plan }: { source: SourceView; plan: AutomationPlan }) {
  const { t } = useTranslation();
  const reason = pauseReason(source.config.enabled, plan.enabled);
  const latest = source.latest_runs.find(({ plan_id }) => plan_id === plan.id);
  const headingId = `automation-plan-${source.id}-${plan.id}`;
  let filePosition = 0;

  return (
    <li className={classes.plan}>
      <Stack gap="xs">
        <Group justify="space-between" wrap="wrap" align="flex-start">
          <div className={classes.planName}>
            <Title order={4} size="h6" id={headingId}><bdi>{plan.name}</bdi></Title>
            {reason ? <Text size="xs" c="var(--md-ink-muted)">{t(`sources.status.${reason}`)}</Text> : null}
          </div>
          <Button component={Link} to={planHref({ directory: source.config.directory, plan_id: plan.id })}
            preventScrollReset size="compact-sm" variant="default" aria-haspopup="dialog" aria-describedby={headingId}>
            {t('plans.edit')}
          </Button>
        </Group>
        <ol className={classes.planSteps}>
          {plan.steps.map(({ id, task }) => <li key={id}>{t(`jobKind.${taskKind(task)}`)}</li>)}
        </ol>
        {plan.triggers?.length ? (
          <ul className={classes.savedTriggers} role="list">
            {plan.triggers.map((trigger) => <SavedTrigger key={trigger.id} trigger={trigger}
              filePosition={trigger.files ? ++filePosition : undefined}
              reason={pauseReason(source.config.enabled, plan.enabled, trigger.enabled)} />)}
          </ul>
        ) : <Text size="xs" c="var(--md-ink-muted)">{t('plans.noTriggers')}</Text>}
        {latest ? (
          <Stack gap={4}>
            <Group gap="xs">
              <Anchor component={Link} to={`/jobs/${encodeURIComponent(latest.job_id)}`} size="sm" aria-describedby={headingId}>
                {t('plans.latest')}
              </Anchor>
              <RunStatusBadges run={latest} compact />
            </Group>
            {isJobActive(latest) ? <RunProgress stages={latest.stages} compact /> : null}
            <RunWaitNotice run={latest} compact />
          </Stack>
        ) : <Text size="xs" c="var(--md-ink-muted)">{t('plans.noRuns')}</Text>}
      </Stack>
    </li>
  );
}

function SavedTrigger({ trigger, filePosition, reason }: {
  trigger: PlanTrigger;
  filePosition?: number;
  reason: ReturnType<typeof pauseReason>;
}) {
  const { t } = useTranslation();

  return (
    <li>
      {trigger.files ? <Stack gap={2}>
        <Text size="sm" fw={500}>{t('fileEvents.position', { position: filePosition })}</Text>
        <FileTriggerSummary files={trigger.files} />
      </Stack> : trigger.schedule ? <SavedSchedule schedule={trigger.schedule} paused={reason !== undefined} />
        : <Text size="sm">{t('plans.scanAdded.title')}</Text>}
      {reason ? <Text size="xs" c="var(--md-ink-muted)">{t(`sources.status.${reason}`)}</Text> : null}
    </li>
  );
}

function SavedSchedule({ schedule, paused }: { schedule: Schedule; paused: boolean }) {
  const { t } = useTranslation();
  const preview = useSchedulePreview(paused ? null : schedule);

  return (
    <>
      <Text size="sm"><ScheduleDescription schedule={schedule} /></Text>
      {preview.data ? <NextRunTime nextAt={preview.data.next_at} timezone={schedule.timezone} /> : null}
      {preview.isError ? <Text size="xs" c="var(--md-ink-muted)">{t('schedules.previewFailed')}</Text> : null}
    </>
  );
}
