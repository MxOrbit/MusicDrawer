import { ActionIcon, Alert, Button, Group, MultiSelect, Pill, Stack, type PillReorderProps } from '@mantine/core';
import { IconChevronLeft } from '@tabler/icons-react';
import { motion } from 'motion/react';
import { useId, useLayoutEffect, useRef, type ComponentProps } from 'react';
import { useTranslation } from 'react-i18next';
import { useReducedUiMotion } from '../../app/motion';
import type { Catalog } from '../../api/refinement';
import { useCatalogs } from '../refinement/queries';
import { catalogName } from './catalogs';
import classes from './TaggingFields.module.css';

interface CatalogOrderFieldProps {
  value: Catalog[];
  onChange: (catalogs: Catalog[]) => void;
  label?: string;
  description?: string;
}

// Apply Mantine's native drag handlers after Motion handles its own props.
const CatalogPill = motion.create(function CatalogPill({ reorderProps, ...props }: ComponentProps<typeof Pill> & {
  reorderProps?: PillReorderProps;
}) {
  return <Pill {...props} {...reorderProps} />;
});

/** The sources to ask and the order to ask them in, shared by every job that looks things up online. */
export function CatalogOrderField({ value, onChange, label, description }: CatalogOrderFieldProps) {
  const { t, i18n } = useTranslation();
  const id = useId();
  const reduced = useReducedUiMotion();
  const field = useRef<HTMLDivElement>(null);
  const pendingFocus = useRef<{ catalog: Catalog; index: number } | null>(null);
  const catalogs = useCatalogs();
  const available = catalogs.data ?? [];
  const unavailable = catalogs.isSuccess ? value.filter((catalog) => !available.includes(catalog)) : [];
  const choices = [...new Set([...available, ...value])];
  const missingNames = new Intl.ListFormat(i18n.resolvedLanguage).format(unavailable.map((catalog) => catalogName(t, catalog)));
  const order = value.join(',');

  useLayoutEffect(() => {
    const moved = pendingFocus.current;
    pendingFocus.current = null;
    if (!moved || value[moved.index] !== moved.catalog) return;
    const pill = field.current?.querySelector<HTMLElement>(`[data-catalog="${moved.catalog}"]`);
    (pill?.querySelector<HTMLElement>('[data-move-earlier]') ?? pill)?.focus({ preventScroll: true });
  }, [value]);

  function moveEarlier(index: number) {
    const next = [...value];
    pendingFocus.current = { catalog: value[index]!, index: index - 1 };
    [next[index - 1], next[index]] = [next[index]!, next[index - 1]!];
    onChange(next);
  }

  return (
    <Stack ref={field} gap="xs">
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
        renderPill={({ option, value: catalog, onRemove, reorderProps, disabled }) => {
          const index = catalog === undefined ? -1 : value.indexOf(catalog);
          const name = catalogName(t, catalog ?? String(option.value));
          // MultiSelect keys pills by value and index. The layout ID follows the catalog when it moves.
          return (
            <CatalogPill
              reorderProps={reorderProps}
              data-catalog={catalog}
              layout={reduced ? false : 'position'}
              layoutId={reduced ? undefined : `${id}-${catalog}`}
              layoutDependency={order}
              withRemoveButton={!disabled}
              disabled={disabled}
              onRemove={onRemove}
              removeButtonProps={{ 'aria-hidden': undefined, 'aria-label': t('tagging.removeCatalog', { name }), tabIndex: 0 }}
            >
              <Group component="span" gap={4} wrap="nowrap">
                {index > 0 && !disabled ? (
                  <ActionIcon
                    data-move-earlier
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
            </CatalogPill>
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
