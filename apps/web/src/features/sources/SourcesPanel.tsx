import { Alert, Anchor, Badge, Button, Group, Loader, Modal, Stack, Text, Title } from '@mantine/core';
import { useState } from 'react';
import { Link, useSearchParams } from 'react-router';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job, Source } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { FolderScope } from './FolderScope';
import { DEFAULT_GRACE_SECONDS, SOURCE_ACTION_KINDS } from './form';
import { SourceFormModal } from './SourceFormModal';
import { sourceFolderLabel } from './labels';
import { useDeleteSource, useRunSource, useSources } from './queries';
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
          <Button onClick={() => setEditor({ source: null })} aria-haspopup="dialog" disabled={!sources.isSuccess}>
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
                <Text size="sm" c="dimmed">{t(source.config.watch ? 'sources.watchOn' : 'sources.watchOff')}</Text>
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
          onEdit={() => setEditor({ source: selected })}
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

function FolderDetail({ source, sources, folderHref, onEdit, onDelete, onJobStarted }: {
  source: Source;
  sources: readonly Source[];
  folderHref: (source: Source | null) => string;
  onEdit: () => void;
  onDelete: () => void;
  onJobStarted: (job: Job) => void;
}) {
  const { t } = useTranslation();
  const run = useRunSource('scan', onJobStarted);
  const { directory, watch, grace_seconds, actions } = source.config;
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
      {run.isError ? (
        <Alert color="red" role="alert">
          {run.error instanceof ApiError
            ? t('sources.runFailedWithDetail', { detail: errorLabel(t, run.error) })
            : t('sources.runFailed')}
        </Alert>
      ) : null}
      <FolderScope directory={directory} sources={sources} folderHref={folderHref} />
      <Group gap="lg">
        <Text size="sm" c="dimmed">{t(watch ? 'sources.watchOn' : 'sources.watchOff')}</Text>
        <Text size="sm" c="dimmed">{t('folderAutomation.graceSummary', { seconds: grace_seconds ?? DEFAULT_GRACE_SECONDS })}</Text>
      </Group>
      <ul className={classes.list} aria-label={t('sources.fact.action')}>
        {SOURCE_ACTION_KINDS.map((kind) => {
          const rule = actions?.find(({ action }) => action.kind === kind);
          const enabled = rule?.enabled ?? false;
          return (
            <li key={kind} className={classes.ruleSummary}>
              <Group gap="xs">
                <Text size="sm" fw={500}>{t(`jobKind.${kind}`)}</Text>
                <Badge color={enabled ? 'green' : 'gray'} variant="light">
                  {t(enabled ? 'folderAutomation.enabled' : 'folderAutomation.disabled')}
                </Badge>
              </Group>
              {rule?.on_discovery ? (
                <Text size="sm" c="dimmed">{t(kind === 'tag' ? 'folderAutomation.tagOnDiscovery' : 'folderAutomation.organizeOnDiscovery')}</Text>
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
