import { Checkbox, SegmentedControl, Stack, Text } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { useFolderLabel } from '../shell/labels';
import { archiveExtrasUnavailable, archiveModes, archiveTargets, type ArchiveMode, type MusicArchiveForm } from './options';
import classes from './MusicArchiveFields.module.css';

export function ArchiveScopeField({ form, sourceDirectory, onChange }: {
  form: MusicArchiveForm;
  sourceDirectory: string;
  onChange: (form: MusicArchiveForm) => void;
}) {
  const { t, i18n } = useTranslation();
  const folderLabel = useFolderLabel();
  const labelId = useId();
  const descriptionId = useId();
  const targets = archiveTargets(form, sourceDirectory);
  const extrasUnavailable = archiveExtrasUnavailable(form, sourceDirectory);
  const directories = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language).format(targets.map(folderLabel));

  return (
    <Stack gap={6}>
      <Text id={labelId} size="sm" fw={500}>{t('musicArchive.scopeLabel')}</Text>
      <SegmentedControl<ArchiveMode>
        fullWidth
        classNames={{ control: classes.outputSegment, label: classes.outputLabel }}
        aria-labelledby={labelId}
        aria-describedby={descriptionId}
        value={form.mode}
        data={archiveModes.map((mode) => ({ value: mode, label: t(`musicArchive.scopeMode.${mode}`) }))}
        onChange={(mode) => onChange({ ...form, mode })}
      />
      <Text id={descriptionId} size="xs" c="dimmed">
        {t(`musicArchive.scopeHelp.${form.mode}`)}
        {targets.length > 0 ? <> {t('musicArchive.scopeTargets', { directories })}</> : null}
      </Text>
      <MotionDisclosure open={form.mode === 'scan' && (targets.length > 0 || extrasUnavailable)}>
        <Checkbox
          label={t('musicArchive.scopeExtras')}
          aria-describedby={descriptionId}
          aria-invalid={extrasUnavailable || undefined}
          error={extrasUnavailable ? <span role="alert">{t('musicArchive.scopeExtrasUnavailable')}</span> : undefined}
          checked={form.includeTargetExtras}
          onChange={(event) => onChange({ ...form, includeTargetExtras: event.currentTarget.checked })}
        />
      </MotionDisclosure>
    </Stack>
  );
}
