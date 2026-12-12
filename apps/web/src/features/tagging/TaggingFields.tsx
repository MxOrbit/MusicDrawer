import { ActionIcon, Alert, Button, Checkbox, Fieldset, Group, MultiSelect, Pill, SegmentedControl, SimpleGrid, Stack, Text } from '@mantine/core';
import { IconChevronLeft } from '@tabler/icons-react';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { Catalog } from '../../api/refinement';
import type { MatchMode } from '../../api/types';
import classes from './TaggingFields.module.css';
import { useCatalogs } from '../refinement/queries';
import { catalogName } from './catalogs';
import { MATCH_MODES, TAG_FIELDS, type TaggingOptions } from './options';

interface TaggingFieldsProps {
  value: TaggingOptions;
  onChange: (value: TaggingOptions) => void;
  rememberSources?: boolean;
  rememberPending?: boolean;
  onRememberSourcesChange?: (remember: boolean) => void;
}

export function TaggingFields({ value, onChange, rememberSources, rememberPending, onRememberSourcesChange }: TaggingFieldsProps) {
  const { t, i18n } = useTranslation();
  const labelId = useId();
  const catalogs = useCatalogs();
  const available = catalogs.data ?? [];
  const unavailable = catalogs.isSuccess ? value.catalogs.filter((catalog) => !available.includes(catalog)) : [];
  const choices = [...new Set([...available, ...value.catalogs])];
  const missingNames = new Intl.ListFormat(i18n.resolvedLanguage).format(unavailable.map((catalog) => catalogName(t, catalog)));

  function moveEarlier(index: number) {
    const next = [...value.catalogs];
    [next[index - 1], next[index]] = [next[index]!, next[index - 1]!];
    onChange({ ...value, catalogs: next });
  }

  return (
    <Stack gap="sm">
      <Stack gap="xs">
        <MultiSelect<Catalog>
          label={t('tagging.catalogs')}
          description={t('tagging.catalogOrder')}
          error={value.catalogs.length === 0 ? t('tagging.selectCatalog') : undefined}
          value={value.catalogs}
          onChange={(selected) => onChange({ ...value, catalogs: selected })}
          disabled={catalogs.isPending}
          loading={catalogs.isPending}
          searchable
          withPillsReorder
          classNames={{ inputField: classes.searchField }}
          inputContainer={onRememberSourcesChange ? (input) => (
            <>
              <Checkbox
                mt="xs"
                mb={6}
                label={t('tagging.rememberSources')}
                checked={rememberSources}
                disabled={catalogs.isPending || rememberPending}
                onChange={(event) => onRememberSourcesChange(event.currentTarget.checked)}
              />
              {input}
            </>
          ) : undefined}
          renderPill={({ option, value: catalog, onRemove, reorderProps, disabled }) => {
            const index = catalog === undefined ? -1 : value.catalogs.indexOf(catalog);
            const name = catalogName(t, catalog ?? String(option.value));
            return (
              <Pill
                {...reorderProps}
                withRemoveButton={!disabled}
                disabled={disabled}
                onRemove={onRemove}
                removeButtonProps={{ 'aria-hidden': undefined, 'aria-label': t('tagging.removeCatalog', { name }), tabIndex: 0 }}
              >
                <Group component="span" gap={4} wrap="nowrap">
                  {index > 0 && !disabled ? (
                    <ActionIcon
                      aria-label={t('tagging.moveCatalogEarlier', { name })}
                      size="xs"
                      variant="subtle"
                      color="gray"
                      onClick={(event) => {
                        event.stopPropagation();
                        moveEarlier(index);
                      }}
                      onMouseDown={(event) => event.stopPropagation()}
                    >
                      <IconChevronLeft size={14} aria-hidden />
                    </ActionIcon>
                  ) : null}
                  {option.label}
                </Group>
              </Pill>
            );
          }}
          data={choices.map((catalog) => {
            const name = catalogName(t, catalog);
            return { value: catalog, label: unavailable.includes(catalog) ? t('tagging.catalogMissing', { name }) : name };
          })}
          comboboxProps={{ withinPortal: true }}
        />
        {unavailable.length > 0 ? (
          <Alert color="yellow" role="alert">{t('tagging.unavailableCatalogs', { names: missingNames })}</Alert>
        ) : null}
        {catalogs.isError ? (
          <Alert color="red" role="alert">
            <Group justify="space-between" gap="xs">
              {t('tagging.catalogLoadFailed')}
              <Button size="compact-xs" variant="subtle" onClick={() => void catalogs.refetch()}>
                {t('tagging.retryCatalogs')}
              </Button>
            </Group>
          </Alert>
        ) : null}
      </Stack>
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
