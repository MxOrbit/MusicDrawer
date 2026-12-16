import { Alert, Button, Group, Modal, NumberInput, Stack, Switch, Text, Textarea } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { Source } from '../../api/types';
import { DirectoryPicker } from '../library/DirectoryPicker';
import type { AutomationNotice } from './AffectedRunsNotice';
import { DEFAULT_GRACE_SECONDS, MAX_GRACE_SECONDS } from './form';
import { FolderScope } from './FolderScope';
import { sourceFolderLabel } from './labels';
import { sourceError, useDeleteSource, useSaveSource } from './queries';
import { integerValue } from './scheduleForm';
import classes from './SourcesPanel.module.css';

interface Props {
  source?: Source;
  sources: readonly Source[];
  onClose: () => void;
  onSaved: (notice: AutomationNotice) => void;
}

export function SourceFormModal({ source, sources, onClose, onSaved }: Props) {
  const { t } = useTranslation();
  const fullScreen = useMediaQuery('(width < 48em)', false, { getInitialValueInEffect: false });
  const [directory, setDirectory] = useState(source?.config.directory ?? '');
  const [enabled, setEnabled] = useState(source?.config.enabled ?? true);
  const [grace, setGrace] = useState<number | string>(source?.config.grace_seconds ?? DEFAULT_GRACE_SECONDS);
  const [ignore, setIgnore] = useState(() => source?.config.ignore?.join('\n') ?? '');
  const [choosing, setChoosing] = useState(false);
  const [attempted, setAttempted] = useState(false);
  const save = useSaveSource(source);
  const duplicate = sources.some((entry) => entry.id !== source?.id && entry.config.directory === directory);
  const graceSeconds = integerValue(grace, 0, MAX_GRACE_SECONDS);

  function submit() {
    setAttempted(true);
    if (save.isPending || graceSeconds === null || duplicate) return;
    save.mutate({ directory, enabled, grace_seconds: graceSeconds, ignore: ignore.split(/\r?\n/).filter((line) => line.trim() !== ''),
      plans: source?.config.plans ?? [] }, {
      onSuccess: ({ affected_runs }) => onSaved({ message: 'folderAutomation.saved', affectedRuns: affected_runs }),
    });
  }

  return (
    <>
      <Modal opened onClose={onClose} centered fullScreen={fullScreen} size="lg" trapFocus={!choosing}
        title={t(source ? 'folderAutomation.editTitle' : 'folderAutomation.addTitle')}
        closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: save.isPending || choosing }}
        closeOnEscape={!save.isPending && !choosing} closeOnClickOutside={false}
        classNames={{ content: classes.editorContent, body: classes.editorBody }}>
        <Stack className={classes.editorScroll} gap="sm">
          <fieldset className={classes.fields} disabled={save.isPending}>
            <Stack gap="md">
              <div>
                <Text fw={500} size="sm">{t('folderAutomation.folder')}</Text>
                <Group justify="space-between" gap="xs">
                  <Text className={classes.path}><bdi>{sourceFolderLabel(t, directory)}</bdi></Text>
                  {!source ? <Button variant="default" size="compact-sm" data-autofocus onClick={() => setChoosing(true)}>
                    {t('newJob.browse')}
                  </Button> : null}
                </Group>
                {source ? <Text size="xs" c="var(--md-ink-muted)">{t('sources.form.folderLocked')}</Text> : null}
                {duplicate ? <Text size="sm" c="red" role="alert">{t('errors.source_directory_in_use')}</Text> : null}
              </div>
              <FolderScope directory={directory} sources={sources} preview={!source} />
              <Switch label={t('folderAutomation.enable')} aria-label={t('folderAutomation.enable')}
                description={t('folderAutomation.pauseHint')} checked={enabled}
                onChange={(event) => setEnabled(event.currentTarget.checked)} />
              <NumberInput label={t('folderAutomation.grace')} description={t('folderAutomation.graceDescription')}
                value={grace} onChange={setGrace} min={0} max={MAX_GRACE_SECONDS}
                allowNegative={false} allowDecimal={false} clampBehavior="none"
                error={attempted && graceSeconds === null ? t('folderAutomation.graceInvalid', { max: MAX_GRACE_SECONDS }) : undefined} />
              <Textarea label={t('folderAutomation.ignore')} description={t('folderAutomation.ignoreHint')}
                value={ignore} onChange={(event) => setIgnore(event.currentTarget.value)} autosize minRows={3} maxRows={8} spellCheck={false} />
            </Stack>
          </fieldset>
        </Stack>
        <Stack className={classes.editorFooter} gap="xs">
          {save.error ? <Alert color="red" role="alert">{sourceError(t, save.error, 'sources.form.saveFailed')}</Alert> : null}
          <Group gap="xs" justify="flex-end">
            <Button variant="default" disabled={save.isPending} onClick={onClose}>{t('controls.cancel')}</Button>
            <Button loading={save.isPending} disabled={duplicate} onClick={submit}>{t('folderAutomation.save')}</Button>
          </Group>
        </Stack>
      </Modal>
      <DirectoryPicker opened={choosing} initialPath={directory} onClose={() => setChoosing(false)} onSelect={setDirectory} />
    </>
  );
}

export function DeleteSourceModal({ source, onClose, onSaved }: Omit<Props, 'source' | 'sources'> & { source: Source }) {
  const { t } = useTranslation();
  const remove = useDeleteSource(source);

  return (
    <Modal opened onClose={onClose} centered title={t('folderAutomation.removeTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: remove.isPending }}
      closeOnEscape={!remove.isPending} closeOnClickOutside={!remove.isPending}>
      <Stack gap="sm">
        <Text className={classes.notice}>{t('folderAutomation.removeWithTriggersConfirm', { folder: sourceFolderLabel(t, source.config.directory) })}</Text>
        {remove.error ? <Alert color="red" role="alert">{sourceError(t, remove.error, 'sources.deleteFailed')}</Alert> : null}
        <Group justify="flex-end" gap="xs">
          <Button variant="default" data-autofocus disabled={remove.isPending} onClick={onClose}>{t('controls.cancel')}</Button>
          <Button color="red" loading={remove.isPending} onClick={() => remove.mutate(undefined, {
            onSuccess: ({ affected_runs }) => onSaved({ message: 'folderAutomation.deleted', affectedRuns: affected_runs }),
          })}>{t('folderAutomation.removeTitle')}</Button>
        </Group>
      </Stack>
    </Modal>
  );
}
