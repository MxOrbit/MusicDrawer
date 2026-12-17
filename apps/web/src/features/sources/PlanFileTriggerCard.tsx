import { ActionIcon, Button, Group, MultiSelect, Radio, SimpleGrid, Stack, Switch, Text, Textarea } from '@mantine/core';
import { IconPlus, IconTrash } from '@tabler/icons-react';
import { useId, type Ref } from 'react';
import { useTranslation } from 'react-i18next';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { fileCategories, fileEventKinds, fileScopes, fileTriggerValues, validFileTrigger,
  type FileConditionDraft } from './fileEventForm';
import { FileTriggerSummary } from './FileTriggerSummary';
import type { FileTriggerDraft, pauseReason, StepDraft } from './form';
import { PlanTriggerOverrides } from './PlanTriggerOverrides';
import { SortablePlanCard } from './SortablePlanCard';
import classes from './SourcesPanel.module.css';

interface Props {
  ref?: Ref<HTMLLIElement>;
  trigger: FileTriggerDraft;
  index: number;
  total: number;
  layoutDependency: string;
  steps: readonly StepDraft[];
  reason: ReturnType<typeof pauseReason>;
  expanded: boolean;
  focusKey?: string;
  dragId: string | null;
  showErrors: boolean;
  onDrag: (id: string | null) => void;
  onChange: (trigger: FileTriggerDraft) => void;
  onMove: (id: string, to: number) => void;
  onRemove: () => void;
  onToggle: () => void;
}

export function PlanFileTriggerCard({ ref, trigger, index, total, layoutDependency, steps, reason, expanded, focusKey, dragId, showErrors,
  onDrag, onChange, onMove, onRemove, onToggle }: Props) {
  const { t } = useTranslation();
  const detailsId = useId();
  const position = index + 1;
  const { files } = trigger;
  const { groups, scope } = files;
  const invalid = showErrors && !validFileTrigger(files);
  const exampleFolder = 'Downloads/Album';
  const exampleFile = scope === 'unit' ? '01.flac' : 'download.done';

  function editFiles(patch: Partial<FileTriggerDraft['files']>) {
    onChange({ ...trigger, files: { ...files, ...patch } });
  }

  function addGroup() {
    const key = (groups.at(-1)?.key ?? -1) + 1;
    editFiles({ groups: [...groups, { key, events: [], categories: [], include: '', paths: '' }] });
  }

  return (
    <SortablePlanCard ref={ref} id={trigger.id} index={index} total={total} layoutDependency={layoutDependency} detailsId={detailsId}
      expanded={expanded} focusKey={focusKey} dragId={dragId}
      labels={{
        title: t('fileEvents.position', { position }),
        drag: t('fileEvents.drag', { position }), up: t('fileEvents.moveUp', { position }),
        down: t('fileEvents.moveDown', { position }), remove: t('fileEvents.remove', { position }),
      }}
      onDrag={onDrag} onToggle={onToggle} onRemove={onRemove} onMove={onMove}
      summary={<>
        {reason ? <Text size="xs" c="var(--md-ink-muted)">{t(`sources.status.${reason}`)}</Text> : null}
        {!expanded ? <FileTriggerSummary files={fileTriggerValues(files)} invalid={invalid} /> : null}
      </>}>
      <Switch label={t('fileEvents.enable')} checked={trigger.enabled}
        onChange={(event) => onChange({ ...trigger, enabled: event.currentTarget.checked })} />
      <fieldset className={classes.overrides}>
        <legend>{t('fileEvents.conditions.title')}</legend>
        <Stack gap="xs">
          <Text size="xs" c="var(--md-ink-muted)">{t('fileEvents.conditions.logic')}</Text>
          {invalid && groups.length === 0 ? <Text size="xs" c="red" role="alert">{t('fileEvents.conditions.incomplete')}</Text> : null}
          {groups.map((group, index) => (
            <FileConditionFields key={group.key} group={group} position={index + 1} showErrors={showErrors}
              onChange={(next) => editFiles({ groups: groups.map((entry) => entry.key === next.key ? next : entry) })}
              onRemove={groups.length > 1 ? () => editFiles({ groups: groups.filter((entry) => entry.key !== group.key) }) : undefined} />
          ))}
          <Group>
            <Button variant="light" size="compact-sm" leftSection={<IconPlus size={15} />} className={classes.wrapButton}
              onClick={addGroup}>{t('fileEvents.conditions.add')}</Button>
          </Group>
          <Textarea label={t('fileEvents.conditions.exclude')} description={t('fileEvents.conditions.excludeHint', { pattern: 'Temp/**' })}
            value={files.exclude} onChange={(event) => editFiles({ exclude: event.currentTarget.value })}
            autosize minRows={1} maxRows={4} spellCheck={false} />
        </Stack>
      </fieldset>
      <Radio.Group label={t('fileEvents.scopeLabel')} value={scope}
        onChange={(value) => {
          const next = fileScopes.find((option) => option === value);
          if (next) editFiles({ scope: next });
        }}>
        <SimpleGrid cols={{ base: 1, xs: 2 }} spacing="xs" mt={6}>
          {fileScopes.map((value) => <Radio key={value} value={value} label={t(`fileEvents.scope.${value}`)} />)}
        </SimpleGrid>
        <Text size="xs" c="var(--md-ink-muted)" mt={6} aria-live="polite">
          {t(`fileEvents.scopeExamples.${scope}`, { file: `${exampleFolder}/${exampleFile}`, folder: exampleFolder })}
        </Text>
        <MotionDisclosure open={scope !== 'unit'}>
          <Text size="xs" c="var(--mantine-color-yellow-light-color)">{t('fileEvents.scopeRisk')}</Text>
        </MotionDisclosure>
      </Radio.Group>
      <PlanTriggerOverrides steps={steps} overrides={trigger.overrides}
        onChange={(overrides) => onChange({ ...trigger, overrides })} />
      <Switch label={t('fileEvents.includeUnmatched')} aria-label={t('fileEvents.includeUnmatched')}
        description={t('fileEvents.includeUnmatchedHint')}
        checked={files.include_unmatched} onChange={(event) => editFiles({ include_unmatched: event.currentTarget.checked })} />
    </SortablePlanCard>
  );
}

function FileConditionFields({ group, position, showErrors, onChange, onRemove }: {
  group: FileConditionDraft;
  position: number;
  showErrors: boolean;
  onChange: (group: FileConditionDraft) => void;
  onRemove?: () => void;
}) {
  const { t } = useTranslation();
  const missingTypes = showErrors && group.categories.length === 0 && group.include.trim() === '';
  const comboboxProps = { withinPortal: false };

  return (
    <fieldset className={classes.fileCondition}>
      <legend>{t('fileEvents.conditions.group', { position })}</legend>
      {onRemove ? (
        <ActionIcon variant="subtle" color="red" className={classes.removeCondition} onClick={onRemove}
          aria-label={t('fileEvents.conditions.remove', { position })}><IconTrash size={16} /></ActionIcon>
      ) : null}
      <Stack gap="xs">
        <MultiSelect<FileConditionDraft['events'][number]> label={t('fileEvents.conditions.event')}
          data={fileEventKinds.map((value) => ({ value, label: t(`fileEvents.kind.${value}`) }))}
          value={group.events} onChange={(events) => onChange({ ...group, events })}
          placeholder={group.events.length === 0 ? t('fileEvents.conditions.choose') : undefined}
          nothingFoundMessage={t('fileEvents.conditions.noOptions')}
          error={showErrors && group.events.length === 0 ? t('fileEvents.conditions.eventRequired') : undefined}
          searchable comboboxProps={comboboxProps} />
        <Stack gap={4}>
          <MultiSelect<FileConditionDraft['categories'][number]> label={t('fileEvents.conditions.type')}
            data={fileCategories.map((value) => ({ value, label: t(`fileEvents.category.${value}`) }))}
            value={group.categories} onChange={(categories) => onChange({ ...group, categories })}
            placeholder={group.categories.length === 0 ? t('fileEvents.conditions.choose') : undefined}
            nothingFoundMessage={t('fileEvents.conditions.noOptions')}
            error={missingTypes ? t('fileEvents.conditions.typeRequired') : undefined}
            searchable comboboxProps={comboboxProps} />
          <Textarea label={t('fileEvents.conditions.include')}
            description={t('fileEvents.conditions.includeHint', { examples: '.flac, cover.jpg, *.done' })}
            value={group.include} onChange={(event) => onChange({ ...group, include: event.currentTarget.value })}
            autosize minRows={1} maxRows={4} spellCheck={false} />
        </Stack>
        <Textarea label={t('fileEvents.conditions.location')}
          description={t('fileEvents.conditions.locationHint', { pattern: 'Downloads/**' })}
          value={group.paths} onChange={(event) => onChange({ ...group, paths: event.currentTarget.value })}
          autosize minRows={1} maxRows={4} spellCheck={false} />
      </Stack>
    </fieldset>
  );
}
