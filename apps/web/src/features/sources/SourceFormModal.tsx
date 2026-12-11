import { Accordion, Alert, Button, Group, Modal, NumberInput, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job, Source, SourceActionKind } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { useCatalogs } from '../refinement/queries';
import { defaultTaggingOptions } from '../tagging/options';
import { FolderScope } from './FolderScope';
import {
  browserTimezone,
  createSourceForm,
  getSourceFormErrors,
  hasRule,
  MAX_GRACE_SECONDS,
  SOURCE_ACTION_KINDS,
  sourceToForm,
  timezoneOptions,
  toSourceConfig,
  validScheduleCount,
  type SourceForm,
} from './form';
import { sourceFolderLabel } from './labels';
import { useRunSource, useSaveSource } from './queries';
import { RuleStatus } from './RuleStatus';
import { SourceRuleFields } from './SourceRuleFields';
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
  const [timezone] = useState(browserTimezone);
  const [timezones] = useState(() => timezoneOptions([
    timezone,
    ...Object.values(form.rules).flatMap((rule) => rule.schedules.map((schedule) => schedule.timezone)),
  ]));
  const [attempted, setAttempted] = useState(false);
  const [openedRules, setOpenedRules] = useState<SourceActionKind[]>([]);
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
  const waitingForCatalogs = hasRule(form, 'tag') && !catalogs.isSuccess;

  function update(changes: Partial<SourceForm>) {
    setForm((current) => ({ ...current, ...changes }));
  }

  function updateRule(kind: SourceActionKind, changes: Partial<SourceForm['rules'][SourceActionKind]>) {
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

  function submit(event: FormEvent) {
    event.preventDefault();
    setAttempted(true);
    if (form.directory === null || errors.grace || errors.quiet || errors.actions.length > 0 || pending || waitingForCatalogs) {
      setOpenedRules((current) => [...new Set([...current, ...errors.actions])]);
      return;
    }
    save.mutate({ config: toSourceConfig({ ...form, directory: form.directory }, tagging), includeExisting: form.includeExisting });
  }

  return (
    <Modal
      opened
      onClose={close}
      title={t(editing ? 'folderAutomation.editTitle' : 'folderAutomation.addTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: pending }}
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
        <form onSubmit={submit} noValidate>
          <fieldset disabled={save.isPending} className={classes.formFields}>
            <Stack gap="md">
              <Stack gap="xs">
                <Group gap="xs" align="flex-end" wrap="nowrap">
                  <TextInput
                    flex={1}
                    label={t('folderAutomation.folder')}
                    description={editing ? t('sources.form.folderLocked') : undefined}
                    placeholder={t('sources.form.folderNone')}
                    value={form.directory === null ? '' : sourceFolderLabel(t, form.directory)}
                    readOnly
                    error={attempted && form.directory === null ? t('folderAutomation.folderRequired') : undefined}
                    classNames={{ input: classes.pathInput }}
                  />
                  {editing ? null : (
                    <Button variant="default" onClick={picker.open} aria-haspopup="dialog">{t('newJob.browse')}</Button>
                  )}
                </Group>
                {form.directory === null ? null : <FolderScope directory={form.directory} sources={sources} preview />}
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
              <Accordion
                multiple
                variant="separated"
                value={openedRules}
                onChange={(values) => setOpenedRules(SOURCE_ACTION_KINDS.filter((kind) => values.includes(kind)))}
              >
                {SOURCE_ACTION_KINDS.map((kind) => (
                  <Accordion.Item key={kind} value={kind}>
                    <Accordion.Control>
                      <Group gap="xs">
                        <Text size="sm" fw={500}>{t(`jobKind.${kind}`)}</Text>
                        <RuleStatus
                          kind={kind}
                          enabled={form.rules[kind].enabled}
                          scheduleCount={validScheduleCount(form.rules[kind].schedules)}
                          watch={kind === 'scan' && form.watch ? true : undefined}
                          onDiscovery={form.rules[kind].onDiscovery}
                        />
                      </Group>
                    </Accordion.Control>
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
              {waitingForCatalogs && catalogs.isError && !openedRules.includes('tag') ? (
                <Alert color="red" role="alert">
                  <Group justify="space-between" gap="xs">
                    {t('tagging.catalogLoadFailed')}
                    <Button size="compact-xs" variant="subtle" onClick={() => void catalogs.refetch()}>{t('tagging.retryCatalogs')}</Button>
                  </Group>
                </Alert>
              ) : null}
              <Group justify="flex-end" gap="xs">
                <Button variant="default" onClick={close}>{t('sources.form.cancel')}</Button>
                <Button type="submit" loading={save.isPending} disabled={waitingForCatalogs}>
                  {t('folderAutomation.save')}
                </Button>
              </Group>
            </Stack>
          </fieldset>
          <DirectoryPicker opened={pickerOpened} initialPath={form.directory ?? ''} onClose={picker.close} onSelect={(directory) => update({ directory })} />
        </form>
      )}
    </Modal>
  );
}
