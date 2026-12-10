import { Alert, Badge, Button, Group, Loader, Modal, Stack, Text, Title } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job, Source } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { useCatalogs } from '../refinement/queries';
import { catalogName, isDefaultCatalog } from '../tagging/catalogs';
import { resolveSourceConfig } from './form';
import { SourceFormModal } from './SourceFormModal';
import { sourceFolderLabel } from './labels';
import { useDeleteSource, useRunSource, useSources } from './queries';
import classes from './SourcesPanel.module.css';

interface SourcesPanelProps {
  /** Called with the job that "Scan now" started. */
  onJobStarted: (job: Job) => void;
}

export function SourcesPanel({ onJobStarted }: SourcesPanelProps) {
  const { t } = useTranslation();
  const sources = useSources();
  const [formOpened, form] = useDisclosure(false);
  const [editing, setEditing] = useState<Source | null>(null);
  const [deleting, setDeleting] = useState<Source | null>(null);
  const run = useRunSource(onJobStarted);

  function openForm(source: Source | null) {
    setEditing(source);
    form.open();
  }

  const runDetail = run.error instanceof ApiError ? errorLabel(t, run.error) : null;

  return (
    <section aria-labelledby="sources-heading" className={classes.panel}>
      <Group justify="space-between" align="center" mb="md">
        <Title order={2} size="h4" id="sources-heading">
          {t('sources.heading')}
        </Title>
        <Button onClick={() => openForm(null)} aria-haspopup="dialog">
          {t('sources.add')}
        </Button>
      </Group>

      {run.isError ? (
        <Alert color="red" role="alert" mb="md">
          {runDetail === null ? t('sources.runFailed') : t('sources.runFailedWithDetail', { detail: runDetail })}
        </Alert>
      ) : null}

      {sources.isPending ? (
        <Group justify="center" p="md">
          <Loader size="sm" />
        </Group>
      ) : sources.isError ? (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('sources.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void sources.refetch()}>
              {t('sources.retry')}
            </Button>
          </Group>
        </Alert>
      ) : sources.data.length === 0 ? (
        <Text c="dimmed" size="sm">
          {t('sources.empty')}
        </Text>
      ) : (
        <ul className={classes.list} aria-label={t('sources.heading')}>
          {sources.data.map((source) => (
            <SourceEntry
              key={source.id}
              source={source}
              running={run.isPending && run.variables === source.id}
              onRun={() => run.mutate(source.id)}
              onEdit={() => openForm(source)}
              onDelete={() => setDeleting(source)}
            />
          ))}
        </ul>
      )}

      <SourceFormModal opened={formOpened} source={editing} onClose={form.close} />
      <DeleteSourceModal source={deleting} onClose={() => setDeleting(null)} />
    </section>
  );
}

interface SourceEntryProps {
  source: Source;
  running: boolean;
  onRun: () => void;
  onEdit: () => void;
  onDelete: () => void;
}

function SourceEntry({ source, running, onRun, onEdit, onDelete }: SourceEntryProps) {
  const { t } = useTranslation();
  const { directory, watch, schedule, action } = resolveSourceConfig(source.config);
  const folder = sourceFolderLabel(t, directory);
  const catalogs = useCatalogs();
  const tagCatalog = action.kind === 'tag' && !isDefaultCatalog(action.tagging.catalog) ? action.tagging.catalog : null;
  const tagCatalogMissing = tagCatalog !== null && tagCatalog !== undefined && catalogs.isSuccess && !catalogs.data.includes(tagCatalog);

  return (
    <li className={classes.entry}>
      <Group justify="space-between" align="flex-start" wrap="wrap" gap="sm">
        <div className={classes.entryText}>
          <Text className={classes.path} fw={600}>
            {folder}
          </Text>
          <dl className={classes.facts}>
            <div>
              <dt>{t('sources.fact.action')}</dt>
              <dd>
                {t(`jobKind.${action.kind}`)}
                {tagCatalog === null || tagCatalog === undefined ? null : ` · ${catalogName(t, tagCatalog)}`}
                {tagCatalogMissing ? (
                  <Badge color="yellow" variant="light" size="sm" ml={6}>
                    {t('sources.catalogMissing')}
                  </Badge>
                ) : null}
              </dd>
            </div>
            <div>
              <dt>{t('sources.fact.watch')}</dt>
              <dd>{watch ? t('sources.watchOn') : t('sources.watchOff')}</dd>
            </div>
            <div>
              <dt>{t('sources.fact.schedule')}</dt>
              <dd>
                {schedule === null
                  ? t('sources.scheduleNone')
                  : t(schedule.enabled ? 'sources.scheduleDaily' : 'sources.schedulePaused', {
                      time: schedule.time,
                      timezone: schedule.timezone,
                    })}
              </dd>
            </div>
          </dl>
        </div>
        <Group gap="xs">
          <Button variant="default" size="compact-sm" loading={running} onClick={onRun} aria-label={t(`sources.runNowFor.${action.kind}`, { folder })}>
            {t(`sources.runNow.${action.kind}`)}
          </Button>
          <Button variant="default" size="compact-sm" onClick={onEdit} aria-haspopup="dialog" aria-label={t('sources.editFor', { folder })}>
            {t('sources.edit')}
          </Button>
          <Button variant="subtle" color="red" size="compact-sm" onClick={onDelete} aria-haspopup="dialog" aria-label={t('sources.deleteFor', { folder })}>
            {t('sources.delete')}
          </Button>
        </Group>
      </Group>
    </li>
  );
}

function DeleteSourceModal({ source, onClose }: { source: Source | null; onClose: () => void }) {
  const { t } = useTranslation();
  const remove = useDeleteSource(onClose);
  const detail = remove.error instanceof ApiError ? errorLabel(t, remove.error) : null;

  function close() {
    remove.reset();
    onClose();
  }

  return (
    <Modal
      opened={source !== null}
      onClose={close}
      title={t('sources.deleteTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      centered
    >
      {source === null ? null : (
        <Stack gap="md">
          <Text size="sm">{t('sources.deleteConfirm', { folder: sourceFolderLabel(t, source.config.directory) })}</Text>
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
              {t('sources.deleteSubmit')}
            </Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}
