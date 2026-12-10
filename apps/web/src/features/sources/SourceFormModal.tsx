import { Alert, Button, Checkbox, Group, Modal, SegmentedControl, Select, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Source, SourceActionKind } from '../../api/types';
import { ArchiveAlbumsFields } from '../albumArchive/ArchiveAlbumsFields';
import { GroupAlbumsFields } from '../albums/GroupAlbumsFields';
import { ArchiveFields } from '../archive/ArchiveFields';
import { errorLabel } from '../jobs/labels';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { TemplateFields } from '../organization/TemplateFields';
import { DEFAULT_RENAME_OPTIONS } from '../organization/templates';
import { TaggingFields } from '../tagging/TaggingFields';
import {
  browserTimezone,
  createSourceForm,
  getSourceFormErrors,
  isSourceFormValid,
  SOURCE_ACTION_KINDS,
  sourceToForm,
  timezoneOptions,
  toSourceConfig,
  type SourceForm,
} from './form';
import { useSaveSource } from './queries';
import classes from './SourcesPanel.module.css';

interface SourceFormModalProps {
  opened: boolean;
  /** The source being edited, or null to add a new one. */
  source: Source | null;
  onClose: () => void;
}

export function SourceFormModal({ opened, source, onClose }: SourceFormModalProps) {
  const { t } = useTranslation();
  return (
    <Modal
      opened={opened}
      onClose={onClose}
      title={source === null ? t('sources.form.addTitle') : t('sources.form.editTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="lg"
      centered
    >
      {opened ? <SourceFormBody source={source} onClose={onClose} /> : null}
    </Modal>
  );
}

function SourceFormBody({ source, onClose }: Omit<SourceFormModalProps, 'opened'>) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const [initialTimezone] = useState(browserTimezone);
  const [form, setForm] = useState<SourceForm>(() =>
    source === null ? createSourceForm(initialTimezone) : sourceToForm(source, initialTimezone),
  );
  const [timezones] = useState(() => timezoneOptions(form.timezone));
  const [attempted, setAttempted] = useState(false);
  const save = useSaveSource(source?.id ?? null, onClose);
  const errors = getSourceFormErrors(form);
  const editing = source !== null;

  function update(changes: Partial<SourceForm>) {
    setForm((current) => ({ ...current, ...changes }));
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    setAttempted(true);
    if (form.directory === null || !isSourceFormValid(form)) {
      return;
    }
    save.mutate(toSourceConfig({ ...form, directory: form.directory }));
  }

  const folderText = form.directory === null ? '' : form.directory === '' ? t('directoryPicker.root') : `/${form.directory}`;
  const failureDetail = save.error instanceof ApiError ? errorLabel(t, save.error) : null;

  return (
    <form onSubmit={submit} noValidate>
      <Stack gap="md">
        <Group gap="xs" align="flex-end" wrap="nowrap">
          <TextInput
            flex={1}
            label={t('sources.form.folder')}
            description={editing ? t('sources.form.folderLocked') : undefined}
            placeholder={t('sources.form.folderNone')}
            value={folderText}
            readOnly
            error={attempted && errors.directory ? t('sources.form.folderRequired') : undefined}
            classNames={{ input: classes.pathInput }}
          />
          {editing ? null : (
            <Button variant="default" onClick={picker.open} aria-haspopup="dialog">
              {t('newJob.browse')}
            </Button>
          )}
        </Group>

        <Stack gap="sm">
          <Checkbox
            label={t('sources.form.watch')}
            description={t('sources.form.watchDescription')}
            checked={form.watch}
            onChange={(event) => update({ watch: event.currentTarget.checked })}
          />
          <Checkbox
            label={t('sources.form.schedule')}
            description={t('sources.form.scheduleDescription')}
            checked={form.scheduleEnabled}
            onChange={(event) => update({ scheduleEnabled: event.currentTarget.checked })}
          />
          {form.scheduleEnabled ? (
            <Group gap="md" align="flex-start" grow>
              <TextInput
                type="time"
                label={t('sources.form.time')}
                value={form.time}
                onChange={(event) => update({ time: event.currentTarget.value })}
                error={attempted && errors.time ? t('sources.form.timeInvalid') : undefined}
              />
              <Select
                searchable
                allowDeselect={false}
                label={t('sources.form.timezone')}
                data={timezones}
                value={form.timezone}
                onChange={(timezone) => update({ timezone: timezone ?? '' })}
                error={attempted && errors.timezone ? t('sources.form.timezoneInvalid') : undefined}
              />
            </Group>
          ) : null}
        </Stack>

        <Stack gap={6}>
          <Text size="sm" fw={500} id="source-action-label">
            {t('sources.form.action')}
          </Text>
          <SegmentedControl
            fullWidth
            orientation="vertical"
            aria-labelledby="source-action-label"
            value={form.kind}
            onChange={(kind) => update({ kind: kind as SourceActionKind })}
            data={SOURCE_ACTION_KINDS.map((kind) => ({ value: kind, label: t(`jobKind.${kind}`) }))}
          />
          <Text size="xs" c="dimmed">
            {t(`newJob.kindDescription.${form.kind}`)}
          </Text>
        </Stack>

        {form.kind === 'tag' ? <TaggingFields value={form.tagging} onChange={(tagging) => update({ tagging })} /> : null}
        {form.kind === 'rename' ? (
          <Stack gap="xs">
            <TemplateFields value={form.rename} onChange={(rename) => update({ rename })} showErrors={attempted} />
            <Button
              variant="subtle"
              size="compact-sm"
              style={{ alignSelf: 'flex-start' }}
              onClick={() => update({ rename: DEFAULT_RENAME_OPTIONS })}
            >
              {t('templates.reset')}
            </Button>
          </Stack>
        ) : null}
        {form.kind === 'archive_tracks' ? (
          <ArchiveFields value={form.archive} onChange={(archive) => update({ archive })} showErrors={attempted} />
        ) : null}

        {form.kind === 'archive_albums' ? (
          <ArchiveAlbumsFields
            value={form.archiveAlbums}
            onChange={(archiveAlbums) => update({ archiveAlbums })}
            showErrors={attempted}
          />
        ) : null}

        {form.kind === 'group_albums' ? (
          <GroupAlbumsFields
            value={form.groupAlbums}
            onChange={(groupAlbums) => update({ groupAlbums })}
            showErrors={attempted}
          />
        ) : null}

        {save.isError ? (
          <Alert color="red" role="alert">
            {failureDetail === null
              ? t('sources.form.saveFailed')
              : t('sources.form.saveFailedWithDetail', { detail: failureDetail })}
          </Alert>
        ) : null}

        <Group justify="flex-end" gap="xs">
          <Button variant="default" onClick={onClose}>
            {t('sources.form.cancel')}
          </Button>
          <Button type="submit" loading={save.isPending}>
            {t('sources.form.save')}
          </Button>
        </Group>
      </Stack>

      <DirectoryPicker
        opened={pickerOpened}
        initialPath={form.directory ?? ''}
        onClose={picker.close}
        onSelect={(directory) => update({ directory })}
      />
    </form>
  );
}
