import { Alert, Button, Group, Modal, NativeSelect, SimpleGrid, Stack, Text, TextInput } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { RuleConfig, TaskRule } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { AutomaticCleanupNotice, CleanupFields } from '../cleanup/CleanupFields';
import { cleanupOptions, newCleanupForm } from '../cleanup/options';
import { MusicArchiveFields } from '../musicArchive/MusicArchiveFields';
import {
  archiveDecisionRisks, defaultMusicArchiveForm, isMusicArchiveFormValid, needsCatalogs,
  toMusicArchiveForm, toMusicArchiveOptions,
} from '../musicArchive/options';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { useCatalogs } from '../refinement/queries';
import { TaggingFields } from '../tagging/TaggingFields';
import { defaultTaggingOptions, isTaggingValid, normalizeTagging } from '../tagging/options';
import { useRuleReferences, useSaveRule } from './queries';
import { isStaleRuleError, RuleEditorError, type RuleReload } from './RuleEditorError';
import { RuleReferences } from './RulesPanelReferences';
import classes from './RulesPanel.module.css';

const ruleKinds = ['tag', 'archive_music', 'cleanup_scan'] as const satisfies readonly RuleConfig['kind'][];

export function RuleEditor({ original, reload, onClose, onSaved }: {
  original?: TaskRule;
  reload: RuleReload;
  onClose: () => void;
  onSaved: () => void;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  const fullScreen = useMediaQuery('(width < 48em)', false, { getInitialValueInEffect: false });
  const initial = original?.config;
  const [name, setName] = useState(original?.name ?? '');
  const [kind, setKind] = useState<RuleConfig['kind']>(initial?.kind ?? 'tag');
  const [taggingDraft, setTagging] = useState(() => initial?.kind === 'tag' ? normalizeTagging(initial.tagging) : null);
  const [archive, setArchive] = useState(() => initial?.kind === 'archive_music'
    ? toMusicArchiveForm(initial.archive_music) : defaultMusicArchiveForm());
  const [cleanup, setCleanup] = useState(() => newCleanupForm(initial?.kind === 'cleanup_scan' ? initial.cleanup_scan : undefined));
  const [showErrors, setShowErrors] = useState(false);
  const save = useSaveRule();
  const references = useRuleReferences(original?.id);
  const catalogs = useCatalogs();
  const tagging = taggingDraft ?? defaultTaggingOptions(catalogs.data);
  const archiving = kind === 'archive_music';
  const cleanedName = name.trim();
  const nameValid = cleanedName.length > 0 && Array.from(cleanedName).length <= 128 && !/\p{Cc}/u.test(cleanedName);
  const waitingForCatalogs = (kind === 'tag' || (archiving && needsCatalogs(archive))) && !catalogs.isSuccess;
  const noArchiveBranches = !archive.albums.enabled && !archive.tracks.enabled;
  const archiveValid = isMusicArchiveFormValid(archive, catalogs.data);
  const canSubmit = nameValid && !waitingForCatalogs && !isStaleRuleError(save.error)
    && (kind !== 'tag' || isTaggingValid(tagging, catalogs.data))
    && (kind !== 'cleanup_scan' || cleanup.categories.length > 0)
    && (!archiving || !noArchiveBranches);
  const busy = save.isPending || reload.isPending;

  function submit() {
    if (busy || !canSubmit) return;
    setShowErrors(true);

    let config: RuleConfig;
    switch (kind) {
      case 'tag':
        config = { kind, tagging };
        break;
      case 'archive_music':
        if (!archiveValid) return;
        config = { kind, archive_music: toMusicArchiveOptions(archive, catalogs.data) };
        break;
      case 'cleanup_scan':
        config = { kind, cleanup_scan: cleanupOptions(cleanup) };
        break;
    }
    save.mutate({ name: cleanedName, config, original }, { onSuccess: onSaved });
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
                <RuleReferences query={references} />
              </>
            ) : null}
            {kind === 'tag' ? <TaggingFields value={tagging} onChange={setTagging} showDecisionNotice={false} /> : null}
            {archiving ? <MusicArchiveFields value={archive} onChange={setArchive} showErrors={showErrors} /> : null}
            {kind === 'cleanup_scan' ? <CleanupFields value={cleanup} onChange={setCleanup} /> : null}
          </Stack>
        </fieldset>
      </Stack>
      <Stack className={classes.editorFooter} gap="xs">
        <AutomaticDecisionNotice {...(archiving ? archiveDecisionRisks(archive) : undefined)} tags={kind === 'tag' && tagging.overwrite} />
        {kind === 'cleanup_scan' && cleanup.autoClean.length > 0 ? <AutomaticCleanupNotice categories={cleanup.autoClean} /> : null}
        {archiving && showErrors && !archiveValid && !noArchiveBranches ? (
          <Alert color="red" role="alert">{t('musicArchive.invalidOptions')}</Alert>
        ) : null}
        {save.error ? <RuleEditorError error={save.error} reload={reload} original={original} replacesEdits /> : null}
        <Group gap="xs" justify="flex-end">
          <Button variant="default" disabled={busy} onClick={onClose}>{t('controls.cancel')}</Button>
          <Button disabled={!canSubmit || busy} loading={save.isPending} onClick={submit}>{t('rules.save')}</Button>
        </Group>
      </Stack>
    </Modal>
  );
}
