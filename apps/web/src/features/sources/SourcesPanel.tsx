import { Alert, Anchor, Badge, Button, Group, Loader, Modal, Stack, Text, Title } from '@mantine/core';
import { useLayoutEffect, useRef, useState, type MouseEventHandler } from 'react';
import { Link, useSearchParams } from 'react-router';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job, Source, SourceConfig } from '../../api/types';
import { toMusicArchiveForm, usesBestAttachment } from '../musicArchive/options';
import { StatusBadge } from '../jobs/StatusBadge';
import { JobStateLine } from '../queue/JobStateLine';
import { useQueue } from '../queue/QueueProvider';
import { QueueJobLink, QueueWaits } from '../queue/QueueWaits';
import { TriggerChip } from '../queue/TriggerChip';
import { errorLabel } from '../jobs/labels';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { FolderScope } from './FolderScope';
import { DEFAULT_GRACE_SECONDS, DEFAULT_WATCH_QUIET_SECONDS, isActionEnabled, isLegacyArchiveKind, sourceActionKinds } from './form';
import { RuleStatus } from './RuleStatus';
import { SourceFormModal } from './SourceFormModal';
import { SourceArchiveSummary } from './SourceArchiveSummary';
import { sourceActionLabel, sourceFolderLabel } from './labels';
import { useDeleteSource, useRunSource, useRunSourceRule, useSources } from './queries';
import classes from './SourcesPanel.module.css';

interface SourcesPanelProps {
  onJobStarted: (job: Job) => void;
}

export function SourcesPanel({ onJobStarted }: SourcesPanelProps) {
  const { t } = useTranslation();
  const sources = useSources();
  const [params, setParams] = useSearchParams();
  const selectedId = params.get('folder');
  const selected = sources.data?.find((source) => source.id === selectedId);
  const [editor, setEditor] = useState<{ source: Source | null } | null>(null);
  const [deleting, setDeleting] = useState<Source | null>(null);
  const editorTrigger = useRef<HTMLButtonElement>(null);

  useLayoutEffect(() => {
    if (editor !== null) return;
    const trigger = editorTrigger.current;
    editorTrigger.current = null;
    if (trigger?.isConnected) trigger.focus({ preventScroll: true });
  }, [editor]);

  function openEditor(source: Source | null, trigger: HTMLButtonElement) {
    editorTrigger.current = trigger;
    setEditor({ source });
  }

  function folderQuery(source: Source | null) {
    const next = new URLSearchParams(params);
    if (source === null) next.delete('folder');
    else next.set('folder', source.id);
    return next.toString();
  }

  function folderHref(source: Source | null) {
    return `?${folderQuery(source)}`;
  }

  function showSaved(source: Source) {
    setEditor(null);
    if (source.id !== selectedId) setParams(folderQuery(source));
  }

  function removeFromView() {
    setDeleting(null);
    setParams(folderQuery(null), { replace: true });
  }

  return (
    <section aria-labelledby="sources-heading" className={classes.panel}>
      <Group justify="space-between" align="center" mb="md">
        <Title order={2} size="h4" id="sources-heading">{t('nav.sources')}</Title>
        {selected === undefined ? (
          <Button onClick={(event) => openEditor(null, event.currentTarget)} aria-haspopup="dialog" disabled={!sources.isSuccess}>
            {t('folderAutomation.addTitle')}
          </Button>
        ) : null}
      </Group>
      {sources.isPending ? (
        <Group justify="center" p="md"><Loader size="sm" /></Group>
      ) : sources.isError ? (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('sources.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void sources.refetch()}>{t('sources.retry')}</Button>
          </Group>
        </Alert>
      ) : selected === undefined ? (
        sources.data.length === 0 ? <Text c="dimmed" size="sm">{t('folderAutomation.empty')}</Text> : (
          <ul className={classes.list} aria-label={t('nav.sources')}>
            {[...sources.data].sort((left, right) => left.config.directory.localeCompare(right.config.directory)).map((source) => (
              <li className={classes.entry} key={source.id}>
                <Anchor className={classes.path} component={Link} to={folderHref(source)} fw={600}>
                  {sourceFolderLabel(t, source.config.directory)}
                </Anchor>
                <FolderTriggers config={source.config} />
              </li>
            ))}
          </ul>
        )
      ) : (
        <FolderDetail
          key={selected.id}
          source={selected}
          sources={sources.data}
          folderHref={folderHref}
          onEdit={(event) => openEditor(selected, event.currentTarget)}
          onDelete={() => setDeleting(selected)}
          onJobStarted={onJobStarted}
        />
      )}
      <SourceFormModal
        opened={editor !== null}
        source={editor?.source ?? null}
        sources={sources.data ?? []}
        onClose={() => setEditor(null)}
        onSaved={showSaved}
        onJobStarted={onJobStarted}
      />
      <DeleteSourceModal source={deleting} onClose={() => setDeleting(null)} onDeleted={removeFromView} />
    </section>
  );
}

function FolderTriggers({ config }: { config: SourceConfig }) {
  const enabledRules = config.actions?.filter((rule) => rule.action.kind !== 'find_duplicates' && (rule.enabled ?? true)) ?? [];
  return (
    <Group gap="xs">
      <RuleStatus
        enabled={sourceActionKinds(config.actions).some((kind) => isActionEnabled(config, kind))}
        scheduleCount={enabledRules.reduce((count, rule) => count + (rule.schedules?.length ?? 0), 0)}
        watch={Boolean(config.watch) && isActionEnabled(config, 'scan')}
        onDiscovery={enabledRules.some((rule) => rule.on_discovery)}
      />
    </Group>
  );
}

function FolderDetail({ source, sources, folderHref, onEdit, onDelete, onJobStarted }: {
  source: Source;
  sources: readonly Source[];
  folderHref: (source: Source | null) => string;
  onEdit: MouseEventHandler<HTMLButtonElement>;
  onDelete: () => void;
  onJobStarted: (job: Job) => void;
}) {
  const { t } = useTranslation();
  const run = useRunSource('scan', onJobStarted);
  const runRule = useRunSourceRule(onJobStarted);
  const runError = runRule.error ?? run.error;
  const { directory, watch, watch_quiet_seconds, grace_seconds, actions } = source.config;
  const folder = sourceFolderLabel(t, directory);

  return (
    <Stack gap="md">
      <Anchor component={Link} to={folderHref(null)} size="sm" w="fit-content">{t('folderAutomation.allFolders')}</Anchor>
      <Group justify="space-between" align="center" gap="sm">
        <Title order={3} size="h5" className={classes.path}>{folder}</Title>
        <Group gap="xs">
          <Button size="compact-sm" loading={run.isPending} onClick={() => run.mutate(source.id)}>{t('sources.runNow.scan')}</Button>
          <Button variant="default" size="compact-sm" aria-haspopup="dialog" onClick={onEdit}>{t('sources.edit')}</Button>
          <Button variant="subtle" color="red" size="compact-sm" aria-haspopup="dialog" onClick={onDelete}>{t('folderAutomation.remove')}</Button>
        </Group>
      </Group>
      {runError ? (
        <Alert color="red" role="alert">
          {runError instanceof ApiError
            ? t('sources.runFailedWithDetail', { detail: errorLabel(t, runError) })
            : t('sources.runFailed')}
        </Alert>
      ) : null}
      <SourceQueue sourceId={source.id} />
      <FolderScope directory={directory} sources={sources} folderHref={folderHref} />
      {watch ? <Text size="sm" c="dimmed">{t('folderAutomation.watchQuietSummary', { seconds: watch_quiet_seconds ?? DEFAULT_WATCH_QUIET_SECONDS })}</Text> : null}
      <Text size="sm" c="dimmed">{t('folderAutomation.graceSummary', { seconds: grace_seconds ?? DEFAULT_GRACE_SECONDS })}</Text>
      {actions?.some(({ action }) => action.kind === 'find_duplicates') ? (
        <Text size="sm" role="note">{t('folderAutomation.duplicatesManualOnly')}</Text>
      ) : null}
      <AutomaticDecisionNotice
        attachments={actions?.some(({ action }) => (
          (action.kind === 'archive_albums' && action.archive_albums.attachment_policy !== 'keep_all')
          || (action.kind === 'group_albums' && action.group_albums.attachment_policy !== 'keep_all')
          || (action.kind === 'archive_music' && usesBestAttachment(toMusicArchiveForm(action.archive_music)))
        ))}
        tags={actions?.some(({ action, enabled }) => (enabled ?? true) && action.kind === 'tag' && action.tagging.overwrite)}
      />
      <ul className={classes.list} aria-label={t('sources.fact.action')}>
        {sourceActionKinds(actions).map((kind) => {
          const rule = actions?.find(({ action }) => action.kind === kind);
          const enabled = isActionEnabled(source.config, kind);
          return (
            <li key={kind} className={classes.ruleSummary}>
              <Group gap="xs">
                <Text size="sm" fw={500}>{sourceActionLabel(t, kind)}</Text>
                {isLegacyArchiveKind(kind) ? <Badge color="gray" variant="outline">{t('musicArchive.automationLegacy')}</Badge> : null}
                <RuleStatus
                  kind={kind}
                  enabled={enabled}
                  scheduleCount={rule?.schedules?.length ?? 0}
                  watch={kind === 'scan' && watch ? true : undefined}
                  onDiscovery={rule?.on_discovery}
                />
                {rule && (kind === 'archive_music' || isLegacyArchiveKind(kind)) ? (
                  <Button
                    variant="default"
                    size="compact-sm"
                    disabled={runRule.isPending && runRule.variables?.kind !== kind}
                    loading={runRule.isPending && runRule.variables?.kind === kind}
                    onClick={() => runRule.mutate({ id: source.id, kind })}
                  >
                    {t('musicArchive.automationRun', { action: sourceActionLabel(t, kind) })}
                  </Button>
                ) : null}
              </Group>
              {rule?.action.kind === 'archive_music' ? (
                <Stack gap={4}>
                  <Text size="xs" c="dimmed">{t('musicArchive.automationManualScope')}</Text>
                  <SourceArchiveSummary form={toMusicArchiveForm(rule.action.archive_music)} />
                </Stack>
              ) : null}
              {rule?.schedules?.map(({ time, timezone = 'UTC' }) => (
                <Text key={`${time}:${timezone}`} size="sm" c="dimmed">
                  {t(enabled ? 'sources.scheduleDaily' : 'sources.schedulePaused', { time, timezone })}
                </Text>
              ))}
            </li>
          );
        })}
      </ul>
    </Stack>
  );
}

function DeleteSourceModal({ source, onClose, onDeleted }: { source: Source | null; onClose: () => void; onDeleted: () => void }) {
  const { t } = useTranslation();
  const remove = useDeleteSource(onDeleted);
  const detail = remove.error instanceof ApiError ? errorLabel(t, remove.error) : null;

  function close() {
    remove.reset();
    onClose();
  }

  return (
    <Modal
      opened={source !== null}
      onClose={close}
      title={t('folderAutomation.removeTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      centered
    >
      {source === null ? null : (
        <Stack gap="md">
          <Text size="sm">{t('folderAutomation.removeConfirm', { folder: sourceFolderLabel(t, source.config.directory) })}</Text>
          {remove.isError ? (
            <Alert color="red" role="alert">
              {detail === null ? t('sources.deleteFailed') : t('sources.deleteFailedWithDetail', { detail })}
            </Alert>
          ) : null}
          <Group justify="flex-end" gap="xs">
            <Button variant="default" onClick={close}>
              {t('sources.form.cancel')}
            </Button>
            <Button color="red" loading={remove.isPending} onClick={() => remove.mutate(source.id)}>
              {t('folderAutomation.removeTitle')}
            </Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}

function SourceQueue({ sourceId }: { sourceId: string }) {
  const { t } = useTranslation();
  const { graph, jobs } = useQueue();
  const entries = graph.nodes.flatMap((node) => {
    const job = jobs.get(node.job_id);
    return job?.origin?.source_id === sourceId && !node.deletion ? [{ node, job }] : [];
  });
  if (entries.length === 0) return null;
  return (
    <section aria-label={t('history.active')}>
      <Title order={4} size="sm" mb="xs">{t('history.active')}</Title>
      <ul className={classes.list}>
        {entries.map(({ node, job }) => (
          <li key={node.id} className={classes.ruleSummary}>
            <Group gap="xs">
              <QueueJobLink node={node} />
              <StatusBadge status={node.status} />
              <TriggerChip job={job} />
            </Group>
            {node.status === 'waiting_for_writes' ? <JobStateLine job={{ ...job, status: node.status }} compact /> : null}
            <QueueWaits node={node} compact />
          </li>
        ))}
      </ul>
    </section>
  );
}
