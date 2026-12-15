import { Accordion, Alert, Badge, Button, Group, Modal, NumberInput, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job, Source } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { needsCatalogs } from '../albumArchive/options';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { needsCatalogs as needsMusicArchiveCatalogs, usesBestAttachment } from '../musicArchive/options';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { useCatalogs } from '../refinement/queries';
import { defaultTaggingOptions } from '../tagging/options';
import { FolderScope } from './FolderScope';
import {
  browserTimezone,
  createSourceForm,
  getSourceFormErrors,
  hasRule,
  isLegacyArchiveKind,
  needsSourceList,
  MAX_GRACE_SECONDS,
  sourceActionKinds,
  sourceToForm,
  timezoneOptions,
  toSourceConfig,
  validScheduleCount,
  type EditableSourceAction,
  type SourceForm,
} from './form';
import { sourceActionLabel, sourceFolderLabel } from './labels';
import { useRunSource, useSaveSource } from './queries';
import { RuleStatus } from './RuleStatus';
import { SourceRuleFields } from './SourceRuleFields';
import { SourceArchiveSummary } from './SourceArchiveSummary';
import classes from './SourcesPanel.module.css';

interface SourceFormModalProps {
  source: Source | null;
  sources: readonly Source[];
  onClose: () => void;
  onSaved: (source: Source) => void;
  onJobStarted: (job: Job) => void;
}

export function SourceFormModal({ opened, ...props }: SourceFormModalProps & { opened: boolean }) {
  return opened ? <SourceFormBody key={props.source?.id ?? 'new'} {...props} /> : null;
}

function SourceFormBody({ source, sources, onClose, onSaved, onJobStarted }: SourceFormModalProps) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const [form, setForm] = useState(() => source === null ? createSourceForm() : sourceToForm(source));
  const actionKinds = sourceActionKinds(form.savedRules);
  const [timezone] = useState(browserTimezone);
  const [timezones] = useState(() => timezoneOptions([
    timezone,
    ...Object.values(form.rules).flatMap((rule) => rule.schedules.map((schedule) => schedule.timezone)),
  ]));
  const [attempted, setAttempted] = useState(false);
  const [openedRules, setOpenedRules] = useState<EditableSourceAction[]>([]);
  const [saved, setSaved] = useState<Source | null>(null);
  const catalogs = useCatalogs();
  const tagging = form.tagging ?? defaultTaggingOptions(catalogs.data);
  const backfill = useRunSource('backfill', (job) => {
    onClose();
    onJobStarted(job);
  });
  const save = useSaveSource(source?.id ?? null, (updated, includeExisting) => {
    if (includeExisting) {
      setSaved(updated);
      backfill.mutate(updated.id);
    } else {
      onSaved(updated);
    }
  });
  const errors = getSourceFormErrors(form, tagging, catalogs.data);
  const editing = source !== null;
  const pending = save.isPending || backfill.isPending;
  const waitingForCatalogs = needsSourceList(form) && !catalogs.isSuccess;
  const catalogPickerVisible = openedRules.includes('tag')
    || (openedRules.includes('archive_music') && needsMusicArchiveCatalogs(form.musicArchive))
    || (openedRules.includes('archive_albums') && needsCatalogs(form.archiveAlbums));
  const showsPolicy = (kind: EditableSourceAction) =>
    form.rules[kind].enabled && (hasRule(form, kind) || openedRules.includes(kind));
  const choosesAttachments = (showsPolicy('group_albums') && form.groupAlbums.attachmentPolicy !== 'keep_all')
    || (showsPolicy('archive_albums') && form.archiveAlbums.attachmentPolicy !== 'keep_all')
    || (hasRule(form, 'archive_music') && usesBestAttachment(form.musicArchive));

  function update(changes: Partial<SourceForm>) {
    setForm((current) => ({ ...current, ...changes }));
  }

  function chooseSource(directory: string) {
    if (directory !== form.directory) {
      update({ directory, musicArchive: { ...form.musicArchive, includeTargetExtras: false } });
    }
  }

  function updateRule(kind: EditableSourceAction, changes: Partial<SourceForm['rules'][EditableSourceAction]>) {
    setForm((current) => ({
      ...current,
      includeExisting: kind === 'tag' && changes.enabled === false ? false : current.includeExisting,
      rules: { ...current.rules, [kind]: { ...current.rules[kind], ...changes } },
    }));
  }

  function close() {
    if (pending) return;
    if (saved !== null) onSaved(saved);
    else onClose();
  }

  function submit() {
    setAttempted(true);
    if (errors.grace || errors.quiet || errors.actions.length > 0 || pending || waitingForCatalogs) {
      setOpenedRules((current) => [...new Set([...current, ...errors.actions])]);
      return;
    }
    save.mutate({ config: toSourceConfig(form, tagging, catalogs.data), includeExisting: form.includeExisting });
  }

  return (
    <Modal
      opened
      onClose={close}
      returnFocus={false}
      title={t(editing ? 'folderAutomation.editTitle' : 'folderAutomation.addTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: pending }}
      classNames={saved === null ? { content: classes.editorContent, body: classes.editorLayout } : undefined}
      size="lg"
      centered
    >
      {saved !== null ? (
        <Stack gap="md">
          {backfill.isError ? (
            <Alert color="red" role="alert">
              {backfill.error instanceof ApiError
                ? t('folderAutomation.backfillFailedWithDetail', { detail: errorLabel(t, backfill.error) })
                : t('folderAutomation.backfillFailed')}
            </Alert>
          ) : <Text size="sm" role="status">{t('folderAutomation.backfillPending')}</Text>}
          <Group gap="xs" justify="flex-end">
            <Button variant="default" disabled={pending} onClick={close}>{t('controls.closeDialog')}</Button>
            {backfill.isError ? <Button onClick={() => backfill.mutate(saved.id)}>{t('sources.retry')}</Button> : null}
          </Group>
        </Stack>
      ) : (
        <form onSubmit={(event) => event.preventDefault()} className={classes.editorLayout} noValidate>
          <div className={classes.editorScroll}>
            <fieldset disabled={save.isPending} className={classes.formFields}>
              <Stack gap="xs">
                <Group gap="xs" align="flex-end" wrap="nowrap">
                  <TextInput
                    flex={1}
                    label={t('folderAutomation.folder')}
                    description={editing ? t('sources.form.folderLocked') : undefined}
                    value={sourceFolderLabel(t, form.directory)}
                    readOnly
                    classNames={{ input: classes.pathInput }}
                  />
                  {editing ? null : (
                    <Button variant="default" onClick={picker.open} aria-haspopup="dialog">{t('newJob.browse')}</Button>
                  )}
                </Group>
                <FolderScope directory={form.directory} sources={sources} preview />
              </Stack>
              {form.watch ? (
                <NumberInput
                  label={t('folderAutomation.watchQuiet')}
                  description={t('folderAutomation.watchQuietDescription')}
                  min={1}
                  max={MAX_GRACE_SECONDS}
                  clampBehavior="none"
                  allowDecimal={false}
                  allowNegative={false}
                  value={form.watchQuietSeconds}
                  onChange={(watchQuietSeconds) => update({ watchQuietSeconds })}
                  error={attempted && errors.quiet ? t('folderAutomation.watchQuietInvalid', { max: MAX_GRACE_SECONDS }) : undefined}
                />
              ) : null}
              <NumberInput
                label={t('folderAutomation.grace')}
                description={t('folderAutomation.graceDescription')}
                min={0}
                max={MAX_GRACE_SECONDS}
                clampBehavior="none"
                allowDecimal={false}
                allowNegative={false}
                value={form.graceSeconds}
                onChange={(graceSeconds) => update({ graceSeconds })}
                error={attempted && errors.grace ? t('folderAutomation.graceInvalid', { max: MAX_GRACE_SECONDS }) : undefined}
              />
              <Text size="sm" c="dimmed">{t('folderAutomation.schedule.missed')}</Text>
              {form.savedRules.some(({ action }) => action.kind === 'find_duplicates') ? (
                <Text size="sm" role="note">{t('folderAutomation.duplicatesManualOnly')}</Text>
              ) : null}
              <Accordion
                multiple
                variant="separated"
                value={openedRules}
                onChange={(values) => setOpenedRules(actionKinds.filter((kind) => values.includes(kind)))}
              >
                {actionKinds.map((kind) => (
                  <Accordion.Item key={kind} value={kind}>
                    <Accordion.Control>
                      <Group gap="xs">
                        <Text size="sm" fw={500}>{sourceActionLabel(t, kind)}</Text>
                        {isLegacyArchiveKind(kind) ? <Badge color="gray" variant="outline">{t('musicArchive.automationLegacy')}</Badge> : null}
                        <RuleStatus
                          kind={kind}
                          enabled={form.rules[kind].enabled}
                          scheduleCount={validScheduleCount(form.rules[kind].schedules)}
                          watch={kind === 'scan' && form.watch ? true : undefined}
                          onDiscovery={form.rules[kind].onDiscovery}
                        />
                      </Group>
                    </Accordion.Control>
                    {kind === 'archive_music' && hasRule(form, kind) && !openedRules.includes(kind) ? (
                      <section aria-label={sourceActionLabel(t, kind)} className={classes.collapsedSummary}>
                        <SourceArchiveSummary form={form.musicArchive} sourceDirectory={form.directory} onDiscovery={form.rules.archive_music.onDiscovery} />
                      </section>
                    ) : null}
                    <Accordion.Panel>
                      <SourceRuleFields
                        kind={kind}
                        form={form}
                        tagging={form.tagging !== null || catalogs.isSuccess ? tagging : null}
                        timezone={timezone}
                        timezones={timezones}
                        showErrors={attempted && errors.actions.includes(kind)}
                        update={update}
                        updateRule={updateRule}
                      />
                    </Accordion.Panel>
                  </Accordion.Item>
                ))}
              </Accordion>
              {save.isError ? (
                <Alert color="red" role="alert">
                  {save.error instanceof ApiError ? t('sources.form.saveFailedWithDetail', { detail: errorLabel(t, save.error) }) : t('sources.form.saveFailed')}
                </Alert>
              ) : null}
              {waitingForCatalogs && catalogs.isError && !catalogPickerVisible ? (
                <Alert color="red" role="alert">
                  <Group justify="space-between" gap="xs">
                    {t('tagging.catalogLoadFailed')}
                    <Button size="compact-xs" variant="subtle" onClick={() => void catalogs.refetch()}>{t('tagging.retryCatalogs')}</Button>
                  </Group>
                </Alert>
              ) : null}
            </fieldset>
          </div>
          <Stack gap="xs" className={classes.saveArea} role="group" aria-label={t('folderAutomation.save')}>
            <AutomaticDecisionNotice attachments={choosesAttachments} tags={showsPolicy('tag') && tagging.overwrite} />
            <Group justify="flex-end" gap="xs">
              <Button variant="default" onClick={close} disabled={pending}>{t('sources.form.cancel')}</Button>
              <Button type="button" onClick={submit} loading={save.isPending} disabled={waitingForCatalogs}>
                {t('folderAutomation.save')}
              </Button>
            </Group>
          </Stack>
          <DirectoryPicker opened={pickerOpened} initialPath={form.directory} onClose={picker.close} onSelect={chooseSource} />
        </form>
      )}
    </Modal>
  );
}
