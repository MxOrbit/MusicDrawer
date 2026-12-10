import { Alert, Checkbox, SegmentedControl, Select, Stack, Text } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { MatchMode, TaggingOptions } from '../../api/types';
import { useCatalogs } from '../refinement/queries';
import { catalogName, DEFAULT_CATALOG, isDefaultCatalog } from './catalogs';
import { MATCH_MODES, withCatalog } from './options';

interface TaggingFieldsProps {
  value: TaggingOptions;
  onChange: (value: TaggingOptions) => void;
}

export function TaggingFields({ value, onChange }: TaggingFieldsProps) {
  const { t } = useTranslation();
  const labelId = useId();
  const catalogs = useCatalogs();
  const selectedCatalog = value.catalog ?? DEFAULT_CATALOG;
  const available = catalogs.data ?? [];
  const missing = catalogs.isSuccess && !available.includes(selectedCatalog);
  const choices = available.includes(selectedCatalog) || catalogs.isSuccess === false ? available : [...available, selectedCatalog];
  const showCatalog = catalogs.isSuccess ? available.length > 1 || !isDefaultCatalog(selectedCatalog) : !isDefaultCatalog(selectedCatalog);

  return (
    <Stack gap="sm">
      {showCatalog ? (
        <Stack gap={6}>
          <Select
            label={t('tagging.catalog')}
            allowDeselect={false}
            value={selectedCatalog}
            onChange={(catalog) => catalog !== null && onChange(withCatalog(value, catalog))}
            data={(choices.includes(selectedCatalog) ? choices : [selectedCatalog, ...choices]).map((catalog) => ({
              value: catalog,
              label: missing && catalog === selectedCatalog ? t('tagging.catalogMissing', { name: catalogName(catalog) }) : catalogName(catalog),
            }))}
            comboboxProps={{ withinPortal: true }}
          />
          {missing ? (
            <Alert color="yellow" role="alert">
              {t('tagging.catalogMissingNotice', { name: catalogName(selectedCatalog) })}
            </Alert>
          ) : null}
          {isDefaultCatalog(selectedCatalog) ? null : (
            <Text size="xs" c="dimmed">
              {t('tagging.catalogMatching', { name: catalogName(selectedCatalog) })}
            </Text>
          )}
        </Stack>
      ) : null}
      <Stack gap={6}>
        <Text size="sm" fw={500} id={labelId}>
          {t('tagging.matchMode')}
        </Text>
        <SegmentedControl
          fullWidth
          aria-labelledby={labelId}
          value={value.match_mode}
          onChange={(mode) => onChange({ ...value, match_mode: mode as MatchMode })}
          data={MATCH_MODES.map((mode) => ({ value: mode, label: t(`tagging.matchModes.${mode}`) }))}
        />
        <Text size="xs" c="dimmed">
          {t(`tagging.matchModeDescription.${value.match_mode}`)}
        </Text>
      </Stack>
      <Checkbox
        label={t('tagging.overwrite')}
        description={t('tagging.overwriteDescription')}
        checked={value.overwrite}
        onChange={(event) => onChange({ ...value, overwrite: event.currentTarget.checked })}
      />
    </Stack>
  );
}
