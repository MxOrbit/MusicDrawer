import { Alert, Button, Group, NativeSelect, SimpleGrid, Stack, Text, TextInput } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { RuleConfig, TaskRule } from '../../api/types';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { useFormatters } from '../../i18n/format';
import { AutomaticCleanupNotice } from '../cleanup/CleanupFields';
import { archiveDecisionRisks, needsCatalogs } from '../musicArchive/options';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { useCatalogs } from '../refinement/queries';
import { isTaggingValid } from '../tagging/options';
import { isRuleNameValid, newRuleForm, ruleConfig, ruleKinds, taggingValues, type RuleForm } from './form';
import { useRuleReferences, useSaveRule } from './queries';
import { isStaleRuleError, RuleEditorError, type RuleReload } from './RuleEditorError';
import { RuleReferences } from './RulesPanelReferences';
import { RuleFields } from './RuleFields';
import classes from './RulesPanel.module.css';
import { MotionModal as Modal } from '../../app/MotionModal';

export function RuleEditor({ original, reload, onClose, onSaved, onReferenceNavigate = onClose }: {
  original?: TaskRule;
  reload: RuleReload;
  onClose: () => void;
  onSaved: (affectedRuns: string[]) => void;
  onReferenceNavigate?: () => void;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  const fullScreen = useMediaQuery('(width < 48em)', false, { getInitialValueInEffect: false });
  const initial = original?.config;
  const [name, setName] = useState(original?.name ?? '');
  const [kind, setKind] = useState<RuleConfig['kind']>(initial?.kind ?? 'tag');
  const [drafts, setDrafts] = useState<Partial<Record<RuleConfig['kind'], RuleForm>>>(() =>
    initial ? { [initial.kind]: newRuleForm(initial.kind, initial) } : {});
  const [showErrors, setShowErrors] = useState(false);
  const save = useSaveRule();
  const references = useRuleReferences(original?.id);
  const catalogs = useCatalogs();
  const form = drafts[kind] ?? newRuleForm(kind);
  const tagging = form.kind === 'tag' ? taggingValues(form.value, catalogs.data) : undefined;
  const archive = form.kind === 'archive_music' ? form.value : undefined;
  const cleanup = form.kind === 'cleanup_scan' ? form.value : undefined;
  const cleanedName = name.trim();
  const nameValid = isRuleNameValid(cleanedName);
  const waitingForCatalogs = (tagging || (archive && needsCatalogs(archive))) && !catalogs.isSuccess;
  const noArchiveBranches = archive && !archive.albums.enabled && !archive.tracks.enabled;
  const config = ruleConfig(form, catalogs.data);
  const canSubmit = nameValid && !waitingForCatalogs && !isStaleRuleError(save.error)
    && (!tagging || isTaggingValid(tagging, catalogs.data))
    && (!cleanup || config !== null)
    && !noArchiveBranches;
  const busy = save.isPending || reload.isPending;

  function submit() {
    if (busy || !canSubmit) return;
    setShowErrors(true);

    if (config) save.mutate({ name: cleanedName, config, original }, { onSuccess: ({ affected_runs }) => onSaved(affected_runs) });
  }

  return (
    <Modal
      opened
      onClose={onClose}
      centered
      size="lg"
      fullScreen={fullScreen}
      title={t(original ? 'rules.edit' : 'rules.create')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: busy }}
      closeOnEscape={!busy}
      closeOnClickOutside={!busy}
      returnFocus={false}
      classNames={{ content: classes.editorContent, body: classes.editorBody }}
    >
      <Stack className={classes.editorScroll} gap="md">
        <fieldset className={classes.fields} disabled={busy}>
          <Stack gap="md">
            {!original ? (
              <Text size="sm">{t('automationSetup.reuse', { folders: t('rules.directories'), plan: t('plans.add') })}</Text>
            ) : null}
            <SimpleGrid cols={{ base: 1, xs: 2 }} spacing="xs">
              <TextInput
                label={t('rules.name')}
                value={name}
                onChange={(event) => setName(event.currentTarget.value)}
                error={name.length > 0 && !nameValid ? t('rules.nameInvalid') : undefined}
                required
                data-autofocus
              />
              <NativeSelect
                label={t('rules.kind')}
                value={kind}
                disabled={original !== undefined}
                data={ruleKinds.map((value) => ({ value, label: t(`jobKind.${value}`) }))}
                onChange={(event) => {
                  const next = ruleKinds.find((entry) => entry === event.currentTarget.value);
                  if (next) setKind(next);
                }}
              />
            </SimpleGrid>
            {original ? (
              <>
                <Text size="xs" c="var(--md-ink-muted)">{t('rules.version', { version: format.number(original.version) })}</Text>
                <RuleReferences query={references} onNavigate={onReferenceNavigate} />
              </>
            ) : null}
            <RuleFields form={form} catalogs={catalogs.data} showErrors={showErrors}
              onChange={(next) => setDrafts((current) => ({ ...current, [next.kind]: next }))} />
          </Stack>
        </fieldset>
      </Stack>
      <Stack className={classes.editorFooter} gap="xs">
        <AutomaticDecisionNotice {...(archive ? archiveDecisionRisks(archive) : undefined)} tags={tagging?.overwrite} />
        {cleanup && cleanup.autoClean.length > 0 ? <AutomaticCleanupNotice categories={cleanup.autoClean} /> : null}
        <MotionDisclosure open={Boolean(archive && showErrors && !config && !noArchiveBranches)}>
          <Alert color="red" role="alert">{t('musicArchive.invalidOptions')}</Alert>
        </MotionDisclosure>
        {save.error ? <RuleEditorError error={save.error} reload={reload} original={original} replacesEdits /> : null}
        <Group gap="xs" justify="flex-end">
          <Button variant="default" disabled={busy} onClick={onClose}>{t('controls.cancel')}</Button>
          <Button disabled={!canSubmit || busy} loading={save.isPending} onClick={submit}>{t('rules.save')}</Button>
        </Group>
      </Stack>
    </Modal>
  );
}
