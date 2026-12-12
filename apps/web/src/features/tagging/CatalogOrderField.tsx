import { ActionIcon, Alert, Button, Checkbox, Group, MultiSelect, Pill, Stack } from '@mantine/core';
import { IconChevronLeft } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import type { Catalog } from '../../api/refinement';
import type { RememberControl } from '../archive/preferences';
import { useCatalogs } from '../refinement/queries';
import { catalogName } from './catalogs';
import classes from './TaggingFields.module.css';

interface CatalogOrderFieldProps {
  value: Catalog[];
  onChange: (catalogs: Catalog[]) => void;
  label?: string;
  description?: string;
  /** Offers to keep the sources and their order for the next job. */
  remember?: RememberControl;
}

/** The sources to ask and the order to ask them in, shared by every job that looks things up online. */
export function CatalogOrderField({ value, onChange, label, description, remember }: CatalogOrderFieldProps) {
  const { t, i18n } = useTranslation();
  const catalogs = useCatalogs();
  const available = catalogs.data ?? [];
  const unavailable = catalogs.isSuccess ? value.filter((catalog) => !available.includes(catalog)) : [];
  const choices = [...new Set([...available, ...value])];
  const missingNames = new Intl.ListFormat(i18n.resolvedLanguage).format(unavailable.map((catalog) => catalogName(t, catalog)));

  function moveEarlier(index: number) {
    const next = [...value];
    [next[index - 1], next[index]] = [next[index]!, next[index - 1]!];
    onChange(next);
  }

  return (
    <Stack gap="xs">
      <MultiSelect<Catalog>
        label={label ?? t('tagging.catalogs')}
        description={description ?? t('tagging.catalogOrder')}
        error={value.length === 0 ? t('tagging.selectCatalog') : undefined}
        value={value}
        onChange={onChange}
        disabled={catalogs.isPending}
        loading={catalogs.isPending}
        searchable
        withPillsReorder
        classNames={{ inputField: classes.searchField }}
        inputContainer={remember ? (input) => (
          <>
            <Checkbox
              mt="xs"
              mb={6}
              label={remember.label ?? t('tagging.rememberSources')}
              checked={remember.checked}
              disabled={catalogs.isPending || remember.disabled}
              onChange={(event) => remember.onChange(event.currentTarget.checked)}
            />
            {input}
          </>
        ) : undefined}
        renderPill={({ option, value: catalog, onRemove, reorderProps, disabled }) => {
          const index = catalog === undefined ? -1 : value.indexOf(catalog);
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
  );
}
