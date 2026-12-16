import { ActionIcon, Badge, Button, CloseButton, Group, NativeSelect, Popover, Stack, Text, TextInput } from '@mantine/core';
import { useDebouncedValue } from '@mantine/hooks';
import { IconFilter, IconPlus, IconSearch, IconX } from '@tabler/icons-react';
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { NUMERIC_FILTER_FIELDS, TAG_FILTER_FIELDS, type TagCondition, type TagFilterField } from '../../api/query';
import classes from './FilterBar.module.css';

const SEARCH_DEBOUNCE_MS = 250;

interface FilterBarProps {
  search: string;
  onSearch: (value: string) => void;
  conditions: readonly TagCondition[];
  onConditions: (next: readonly TagCondition[]) => void;
  /** Names where the tag values come from, so a chip says "Current · Album = Blue Train" next to a job's results. */
  conditionSource?: string;
  /** Controls placed after the tag filters, such as a job's outcome select. */
  trailing?: ReactNode;
  /** Extra chips, such as the selected-only toggle. */
  extraChips?: ReactNode;
  searchLabel: string;
  onClear: () => void;
  onSearchPending?: (pending: boolean) => void;
  saveSearchOnLeave?: boolean;
}

export function FilterBar({ search, onSearch, conditions, onConditions, conditionSource, trailing, extraChips, searchLabel, onClear, onSearchPending, saveSearchOnLeave = false }: FilterBarProps) {
  const { t } = useTranslation();
  const [input, setInput] = useState(search);
  const [debounced] = useDebouncedValue(input.trim(), SEARCH_DEBOUNCE_MS);
  const emitted = useRef(search);
  const field = useRef<HTMLInputElement>(null);
  const pending = input.trim() !== search;
  const commitDraft = useRef<() => void>(() => {});

  useLayoutEffect(() => {
    commitDraft.current = () => {
      if (pending) onSearch(input.trim());
    };
  }, [input, pending, onSearch]);

  // An album link can open before the search debounce finishes.
  useEffect(() => {
    if (!saveSearchOnLeave) return;
    return () => commitDraft.current();
  }, [saveSearchOnLeave]);

  useEffect(() => {
    onSearchPending?.(pending);
  }, [pending, onSearchPending]);

  // "/" jumps to the search field, as in most list-based tools.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const target = event.target as HTMLElement;
      const typing = target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName);
      if (event.key === '/' && !typing && !event.metaKey && !event.ctrlKey && !event.altKey) {
        event.preventDefault();
        field.current?.focus();
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);

  useEffect(() => {
    if (debounced !== emitted.current) {
      emitted.current = debounced;
      onSearch(debounced);
    }
  }, [debounced, onSearch]);

  useEffect(() => {
    if (search !== emitted.current) {
      emitted.current = search;
      setInput(search);
    }
  }, [search]);

  const fieldLabel = (field: string) => t(`refinement.fields.${field}`);
  const active = search !== '' || conditions.length > 0;

  return (
    <div>
      <div className={classes.bar}>
        <TextInput
          ref={field}
          className={classes.search}
          type="search"
          aria-label={searchLabel}
          placeholder={t('filters.searchPlaceholder')}
          leftSection={<IconSearch size={16} aria-hidden />}
          value={input}
          onChange={(event) => setInput(event.currentTarget.value)}
          rightSection={input === '' ? null : <CloseButton aria-label={t('files.clearSearch')} onClick={() => setInput('')} />}
        />
        <TagFilters conditions={conditions} onChange={onConditions} fieldLabel={fieldLabel} />
        {trailing}
      </div>
      {active || extraChips ? (
        <div className={classes.chips}>
          {conditions.map((condition) => {
            const text = `${fieldLabel(condition.field)} = ${condition.value}`;
            return (
              <span key={condition.field} className={classes.chip}>
                {conditionSource ? <span className={classes.chipSource}>{conditionSource} ·</span> : null}
                <span className={classes.chipText}>{text}</span>
                <CloseButton
                  size="xs"
                  aria-label={t('filters.removeCondition', { condition: text })}
                  onClick={() => onConditions(conditions.filter((other) => other.field !== condition.field))}
                />
              </span>
            );
          })}
          {extraChips}
          {active ? (
            <Button variant="subtle" size="compact-xs" onClick={onClear}>
              {t('filters.clear')}
            </Button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

function TagFilters({ conditions, onChange, fieldLabel }: { conditions: readonly TagCondition[]; onChange: (next: readonly TagCondition[]) => void; fieldLabel: (field: string) => string }) {
  const { t } = useTranslation();
  const [opened, setOpened] = useState(false);
  const [draft, setDraft] = useState<TagCondition[]>([]);

  function open() {
    setDraft(conditions.length > 0 ? conditions.map((condition) => ({ ...condition })) : [{ field: 'title', value: '' }]);
    setOpened(true);
  }

  const unused = (current: TagFilterField) =>
    TAG_FILTER_FIELDS.filter((field) => field === current || !draft.some((condition) => condition.field === field));
  const freeField = TAG_FILTER_FIELDS.find((field) => !draft.some((condition) => condition.field === field));

  function apply() {
    onChange(draft.filter((condition) => condition.value.trim() !== '').map((condition) => ({ ...condition, value: condition.value.trim() })));
    setOpened(false);
  }

  return (
    <Popover opened={opened} onChange={setOpened} position="bottom-start" trapFocus withArrow shadow="md">
      <Popover.Target>
        <Button
          variant="default"
          leftSection={<IconFilter size={16} aria-hidden />}
          rightSection={conditions.length > 0 ? <Badge size="sm" variant="light" aria-hidden>{conditions.length}</Badge> : undefined}
          aria-haspopup="dialog"
          aria-expanded={opened}
          aria-label={conditions.length > 0 ? t('filters.tagFiltersActive', { count: conditions.length }) : t('filters.tagFilters')}
          onClick={() => (opened ? setOpened(false) : open())}
        >
          {t('filters.tagFilters')}
        </Button>
      </Popover.Target>
      <Popover.Dropdown className={classes.popover} role="dialog" aria-label={t('filters.tagFilters')}>
        <Stack gap="sm">
          {draft.map((condition, index) => (
            <div key={condition.field} className={classes.condition}>
              <NativeSelect
                label={index === 0 ? t('filters.field') : undefined}
                aria-label={t('filters.field')}
                value={condition.field}
                onChange={(event) =>
                  setDraft(draft.map((other, at) => (at === index ? { ...other, field: event.currentTarget.value as TagFilterField, value: '' } : other)))
                }
                data={unused(condition.field).map((field) => ({ value: field, label: fieldLabel(field) }))}
              />
              <TextInput
                label={index === 0 ? t('filters.equals') : undefined}
                aria-label={t('filters.equalsField', { field: fieldLabel(condition.field) })}
                value={condition.value}
                inputMode={NUMERIC_FILTER_FIELDS.includes(condition.field) ? 'numeric' : undefined}
                onChange={(event) => {
                  const value = event.currentTarget.value;
                  if (NUMERIC_FILTER_FIELDS.includes(condition.field) && !/^\d*$/.test(value)) return;
                  setDraft(draft.map((other, at) => (at === index ? { ...other, value } : other)));
                }}
                onKeyDown={(event) => {
                  if (event.key === 'Enter') apply();
                }}
              />
              <ActionIcon
                variant="subtle"
                color="gray"
                aria-label={t('filters.removeRow', { field: fieldLabel(condition.field) })}
                onClick={() => setDraft(draft.filter((_, at) => at !== index))}
              >
                <IconX size={16} aria-hidden />
              </ActionIcon>
            </div>
          ))}
          <Group justify="space-between">
            <Button
              variant="subtle"
              size="compact-sm"
              leftSection={<IconPlus size={14} aria-hidden />}
              disabled={freeField === undefined}
              onClick={() => freeField && setDraft([...draft, { field: freeField, value: '' }])}
            >
              {t('filters.addCondition')}
            </Button>
            <Button size="compact-sm" onClick={apply}>
              {t('filters.apply')}
            </Button>
          </Group>
          <Text size="xs" c="dimmed">{t('filters.allMustMatch')}</Text>
        </Stack>
      </Popover.Dropdown>
    </Popover>
  );
}
