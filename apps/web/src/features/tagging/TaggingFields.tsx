import { Checkbox, Fieldset, SimpleGrid, Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { RememberControl } from '../archive/preferences';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { CatalogOrderField } from './CatalogOrderField';
import { MatchModeField } from './MatchModeField';
import { TAG_FIELDS, type TaggingOptions } from './options';
import { PreferSourceCache } from './PreferSourceCache';
import classes from './TaggingFields.module.css';

interface TaggingFieldsProps {
  value: TaggingOptions;
  onChange: (value: TaggingOptions) => void;
  rememberSources?: boolean;
  rememberPending?: boolean;
  onRememberSourcesChange?: (remember: boolean) => void;
  rememberMode?: RememberControl;
  showDecisionNotice?: boolean;
}

export function TaggingFields({
  value, onChange, rememberSources, rememberPending, onRememberSourcesChange, rememberMode, showDecisionNotice = true,
}: TaggingFieldsProps) {
  const { t } = useTranslation();

  return (
    <Stack gap="sm" className={classes.lookupSettings}>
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
      <MatchModeField context="tagging" value={value.match_mode} remember={rememberMode}
        onChange={(match_mode) => onChange({ ...value, match_mode })} />
      <Checkbox
        label={t('tagging.overwrite')}
        description={t('tagging.overwriteDescription')}
        checked={value.overwrite}
        onChange={(event) => onChange({ ...value, overwrite: event.currentTarget.checked })}
      />
      {showDecisionNotice ? <AutomaticDecisionNotice tags={value.overwrite} /> : null}
    </Stack>
  );
}
