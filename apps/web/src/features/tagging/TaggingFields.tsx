import { Checkbox, Fieldset, SegmentedControl, SimpleGrid, Stack, Text } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { MatchMode } from '../../api/types';
import { CatalogOrderField } from './CatalogOrderField';
import { MATCH_MODES, TAG_FIELDS, type TaggingOptions } from './options';
import { PreferSourceCache } from './PreferSourceCache';

interface TaggingFieldsProps {
  value: TaggingOptions;
  onChange: (value: TaggingOptions) => void;
  rememberSources?: boolean;
  rememberPending?: boolean;
  onRememberSourcesChange?: (remember: boolean) => void;
}

export function TaggingFields({ value, onChange, rememberSources, rememberPending, onRememberSourcesChange }: TaggingFieldsProps) {
  const { t } = useTranslation();
  const labelId = useId();

  return (
    <Stack gap="sm">
      <CatalogOrderField
        value={value.catalogs}
        onChange={(catalogs) => onChange({ ...value, catalogs })}
        remember={onRememberSourcesChange ? {
          checked: rememberSources ?? false,
          disabled: rememberPending ?? false,
          onChange: onRememberSourcesChange,
        } : undefined}
      />
      <PreferSourceCache checked={value.prefer_cache ?? true} onChange={(prefer_cache) => onChange({ ...value, prefer_cache })} />
      <Fieldset legend={t('tagging.fields')} variant="unstyled">
        <Checkbox
          label={t('tagging.selectAllFields')}
          checked={value.fields.length === TAG_FIELDS.length}
          indeterminate={value.fields.length > 0 && value.fields.length < TAG_FIELDS.length}
          mb="xs"
          onChange={(event) => onChange({ ...value, fields: event.currentTarget.checked ? [...TAG_FIELDS] : [] })}
        />
        <SimpleGrid cols={{ base: 1, xs: 2 }} spacing="xs" verticalSpacing="xs">
          {TAG_FIELDS.map((field) => (
            <Checkbox
              key={field}
              label={t(field === 'artwork' ? 'tagging.artwork' : `refinement.fields.${field}`)}
              checked={value.fields.includes(field)}
              onChange={(event) => {
                const checked = event.currentTarget.checked;
                const fields = TAG_FIELDS.filter((entry) => entry === field ? checked : value.fields.includes(entry));
                onChange({ ...value, fields });
              }}
            />
          ))}
        </SimpleGrid>
        {value.fields.length === 0 ? <Text size="xs" c="red" mt="xs" role="alert">{t('tagging.selectField')}</Text> : null}
      </Fieldset>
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
