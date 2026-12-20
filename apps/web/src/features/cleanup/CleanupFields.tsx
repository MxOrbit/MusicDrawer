import { NumberInput, Stack, Switch, Text } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import { CLEANUP_CATEGORIES, MAX_GRACE_HOURS, type CleanupForm } from './options';
import classes from './Cleanup.module.css';

export function CleanupFields({ value, onChange }: {
  value: CleanupForm;
  onChange: (value: CleanupForm) => void;
}) {
  const { t } = useTranslation();
  const validationId = useId();
  const warningId = useId();
  const { categories, autoClean, forceInvalidSymlinks } = value;
  const empty = categories.length === 0;
  return (
    <fieldset className={classes.categories} aria-describedby={empty ? validationId : undefined}>
      <legend>{t('cleanup.scanCategories')}</legend>
      <div className={classes.categoryHeading} aria-hidden="true">
        <span>{t('cleanup.filterCategory')}</span>
        <span>{t('newJob.submit.cleanup_scan')}</span>
        <span>{t('cleanup.autoCleanColumn')}</span>
      </div>
      {CLEANUP_CATEGORIES.map((category) => {
        const label = t(`cleanup.category.${category}`);
        const scanning = categories.includes(category);
        return (
          <div className={classes.category} key={category}>
            <span>{label}</span>
            <Switch size="xs" aria-label={t('cleanup.scanCategory', { category: label })} checked={scanning}
              onChange={(event) => {
                const scan = event.currentTarget.checked;
                const nextCategories = CLEANUP_CATEGORIES.filter((entry) => entry === category ? scan : categories.includes(entry));
                const nextAuto = scanning && !scan ? autoClean.filter((entry) => entry !== category) : autoClean;
                onChange({ ...value, categories: nextCategories, autoClean: nextAuto, forceInvalidSymlinks: forceInvalidSymlinks && nextAuto.includes('invalid_symlink') });
              }} />
            <Switch size="xs" aria-label={t('cleanup.autoCleanCategory', { category: label })}
              checked={autoClean.includes(category)} disabled={!scanning}
              onChange={(event) => {
                const automatic = event.currentTarget.checked;
                const nextAuto = CLEANUP_CATEGORIES.filter((entry) => entry === category ? automatic : autoClean.includes(entry));
                onChange({ ...value, autoClean: nextAuto, forceInvalidSymlinks: forceInvalidSymlinks && nextAuto.includes('invalid_symlink') });
              }} />
          </div>
        );
      })}
      {autoClean.length > 0 ? (
        <NumberInput mt="xs" label={t('cleanup.graceHours')} description={t('cleanup.graceHint')}
          value={value.graceHours} min={0} max={MAX_GRACE_HOURS} allowNegative={false} allowDecimal={false}
          clampBehavior="strict" required error={value.graceHours === ''}
          onChange={(graceHours) => onChange({ ...value, graceHours })} />
      ) : null}
      {autoClean.includes('invalid_symlink') ? (
        <Stack gap={4} className={classes.forceOption}>
          <Switch size="sm" label={t('cleanup.forceInvalidSymlinks')} checked={forceInvalidSymlinks} aria-describedby={warningId}
            onChange={(event) => onChange({ ...value, forceInvalidSymlinks: event.currentTarget.checked })} />
          <Text id={warningId} size="xs">{t('cleanup.forceInvalidSymlinksWarning')}</Text>
        </Stack>
      ) : null}
      {empty ? <Text id={validationId} size="sm" c="red" role="status" mt="xs">{t('cleanup.chooseCategory')}</Text> : null}
    </fieldset>
  );
}

export function AutomaticCleanupNotice({ categories }: { categories: CleanupForm['autoClean'] }) {
  const { t, i18n } = useTranslation();
  const removed = categories.filter((category) => category !== 'empty_embedded_lyrics');
  const list = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language);
  return (
    <Stack gap={4} role="note" className={classes.disclosure}>
      <Text size="xs" fw={600}>{t('cleanup.irreversible')}</Text>
      {removed.length > 0 ? <Text size="xs">{t('cleanup.autoRemove', {
        categories: list.format(removed.map((category) => t(`cleanup.category.${category}`))),
      })}</Text> : null}
      {categories.includes('invalid_symlink') ? <Text size="xs">{t('cleanup.removesLink')}</Text> : null}
      {categories.includes('empty_embedded_lyrics') ? <Text size="xs">{t('cleanup.editsEmbeddedLyrics')}</Text> : null}
    </Stack>
  );
}
