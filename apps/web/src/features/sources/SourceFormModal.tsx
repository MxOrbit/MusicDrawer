import { Alert, Button, Group, NativeSelect, NumberInput, Stack, Switch, Text, Textarea } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { Source } from '../../api/types';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { DirectoryPicker } from '../library/DirectoryPicker';
import type { AutomationNotice } from './AffectedRunsNotice';
import { defaultQuiet, patternLines, quietModes } from './fileEventForm';
import { DEFAULT_GRACE_SECONDS, MAX_SOURCE_SECONDS } from './form';
import { FolderScope } from './FolderScope';
import { sourceFolderLabel } from './labels';
import { sourceError, useDeleteSource, useSaveSource } from './queries';
import { integerValue } from './scheduleForm';
import classes from './SourcesPanel.module.css';
import { MotionModal as Modal } from '../../app/MotionModal';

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
  const savedQuiet = source?.config.quiet;
  const [quietDelay, setQuietDelay] = useState<number | string>(savedQuiet?.seconds ?? defaultQuiet.seconds);
  const [quietMode, setQuietMode] = useState(savedQuiet?.mode ?? defaultQuiet.mode);
  const [includeIgnored, setIncludeIgnored] = useState(savedQuiet?.include_ignored ?? defaultQuiet.include_ignored);
  const [choosing, setChoosing] = useState(false);
  const [attempted, setAttempted] = useState(false);
  const advanced = useRef<HTMLDetailsElement>(null);
  const save = useSaveSource(source);
  const duplicate = sources.some((entry) => entry.id !== source?.id && entry.config.directory === directory);
  const plans = source?.config.plans ?? [];
  const hasFileTriggers = plans.some((plan) => plan.triggers?.some(({ files }) => files != null));
  const graceSeconds = integerValue(grace, 0, MAX_SOURCE_SECONDS);
  const quietSeconds = integerValue(quietDelay, 0, MAX_SOURCE_SECONDS);

  function submit() {
    setAttempted(true);
    if (graceSeconds === null && advanced.current) advanced.current.open = true;
    if (save.isPending || graceSeconds === null || duplicate || (hasFileTriggers && quietSeconds === null)) return;
    const quiet = hasFileTriggers && quietSeconds !== null
      ? { seconds: quietSeconds, mode: quietMode, include_ignored: includeIgnored } : savedQuiet;
    save.mutate({ directory, enabled, grace_seconds: graceSeconds, ignore: patternLines(ignore), plans, quiet }, {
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
              {!source ? <Text size="sm">{t('automationSetup.next', { plan: t('plans.add') })}</Text> : null}
              <Switch label={t('folderAutomation.enable')} aria-label={t('folderAutomation.enable')}
                description={t('folderAutomation.pauseHint')} checked={enabled}
                onChange={(event) => setEnabled(event.currentTarget.checked)} />
              <details ref={advanced} className={classes.warningDisclosure} open={Boolean(source)}>
                <summary>{t('automationSetup.advanced')}</summary>
                <Stack gap="sm" mt="xs">
                  <NumberInput label={t('folderAutomation.grace')} description={t('folderAutomation.graceDescription')}
                    value={grace} onChange={setGrace} min={0} max={MAX_SOURCE_SECONDS}
                    allowNegative={false} allowDecimal={false} clampBehavior="none"
                    error={attempted && graceSeconds === null ? t('folderAutomation.graceInvalid', { max: MAX_SOURCE_SECONDS }) : undefined} />
                  <Textarea label={t('folderAutomation.ignore')} description={t('folderAutomation.ignoreHint')}
                    value={ignore} onChange={(event) => setIgnore(event.currentTarget.value)} autosize minRows={3} maxRows={8} spellCheck={false} />
                </Stack>
              </details>
              <MotionDisclosure open={hasFileTriggers}>
                <fieldset className={classes.overrides}>
                  <legend>{t('fileEvents.quiet.title')}</legend>
                  <Stack gap="sm">
                    <NumberInput label={t('fileEvents.quiet.seconds')} description={t('fileEvents.quiet.secondsHint')}
                      value={quietDelay} onChange={setQuietDelay} min={0} max={MAX_SOURCE_SECONDS}
                      allowNegative={false} allowDecimal={false} clampBehavior="none"
                      error={attempted && quietSeconds === null ? t('folderAutomation.graceInvalid', { max: MAX_SOURCE_SECONDS }) : undefined} />
                    <NativeSelect label={t('fileEvents.quiet.modeLabel')} value={quietMode}
                      data={quietModes.map((value) => ({ value, label: t(`fileEvents.quiet.mode.${value}`) }))}
                      onChange={(event) => {
                        const mode = quietModes.find((value) => value === event.currentTarget.value);
                        if (mode) setQuietMode(mode);
                      }} />
                    <Switch label={t('fileEvents.quiet.includeIgnored')} aria-label={t('fileEvents.quiet.includeIgnored')}
                      description={t('fileEvents.quiet.includeIgnoredHint')}
                      checked={includeIgnored} onChange={(event) => setIncludeIgnored(event.currentTarget.checked)} />
                  </Stack>
                </fieldset>
              </MotionDisclosure>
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
