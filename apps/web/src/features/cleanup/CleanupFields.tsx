import { Stack, Switch, Text } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { CleanupCategory } from '../../api/cleanup';
import { CLEANUP_CATEGORIES } from './options';
import classes from './Cleanup.module.css';

export function CleanupFields({ categories, onChange }: {
  categories: readonly CleanupCategory[];
  onChange: (categories: CleanupCategory[]) => void;
}) {
  const { t } = useTranslation();
  const validationId = useId();
  const empty = categories.length === 0;
  return (
    <fieldset className={classes.categories} aria-describedby={empty ? validationId : undefined}>
      <legend>{t('cleanup.scanCategories')}</legend>
      <Stack gap={0}>
        {CLEANUP_CATEGORIES.map((category) => (
          <Switch
            key={category}
            size="sm"
            labelPosition="left"
            className={classes.category}
            label={t(`cleanup.category.${category}`)}
            checked={categories.includes(category)}
            onChange={(event) => {
              const scan = event.currentTarget.checked;
              onChange(CLEANUP_CATEGORIES.filter((entry) => entry === category ? scan : categories.includes(entry)));
            }}
          />
        ))}
      </Stack>
      {empty ? <Text id={validationId} size="sm" c="red" role="status" mt="xs">{t('cleanup.chooseCategory')}</Text> : null}
    </fieldset>
  );
}
