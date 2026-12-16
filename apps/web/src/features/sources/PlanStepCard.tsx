import { ActionIcon, Alert, Button, Group, NativeSelect, Stack, Switch, Text, UnstyledButton } from '@mantine/core';
import { IconArrowDown, IconArrowUp, IconChevronDown, IconGripVertical, IconTrash } from '@tabler/icons-react';
import { useLayoutEffect, useRef, type DragEvent } from 'react';
import { useTranslation } from 'react-i18next';
import type { Catalog } from '../../api/refinement';
import type { RuleConfig, TaskRule } from '../../api/types';
import { archiveTargets, toMusicArchiveForm } from '../musicArchive/options';
import { RuleFields } from '../rules/RuleFields';
import { RuleFormSummary, RuleSummary } from '../rules/RuleSummary';
import { newRuleForm } from '../rules/form';
import { allowsTargetExtras, referencedRule, stepConfig, stepModes, taskKind, type StepDraft, type TriggerDraft } from './form';
import classes from './SourcesPanel.module.css';

interface Props {
  step: StepDraft;
  triggers: readonly TriggerDraft[];
  index: number;
  total: number;
  directory: string;
  catalogs?: readonly Catalog[];
  rules?: readonly TaskRule[];
  expanded: boolean;
  focused: boolean;
  focusKey?: string;
  showErrors: boolean;
  dragId: string | null;
  onDrag: (id: string | null) => void;
  onToggle: () => void;
  onRemove: () => void;
  onMove: (id: string, to: number) => void;
  onChange: (step: StepDraft) => void;
  onSaveCopy: (config: RuleConfig, trigger: HTMLButtonElement) => void;
  onEditRule: (rule: TaskRule, trigger: HTMLButtonElement) => void;
  onConvertRule: (rule: TaskRule, stepId: string) => void;
}

export function PlanStepCard({ step, triggers, index, total, directory, catalogs, rules, expanded, focused, focusKey, showErrors,
  dragId, onDrag, onToggle, onRemove, onMove, onChange, onSaveCopy, onEditRule, onConvertRule }: Props) {
  const { t } = useTranslation();
  const header = useRef<HTMLButtonElement>(null);
  const moveUp = useRef<HTMLButtonElement>(null);
  const moveDown = useRef<HTMLButtonElement>(null);
  const moveDirection = useRef<'up' | 'down' | null>(null);
  const position = index + 1;
  const { id, task, mode } = step;
  const kind = taskKind(task);
  const options = stepModes(task);
  const reference = referencedRule(task, rules);
  const matching = rules?.filter((rule) => rule.config.kind === kind) ?? [];
  const config = stepConfig(step, triggers, catalogs, directory);
  const archive = task.kind === 'inline' && task.form.kind === 'archive_music' ? task.form.value
    : reference?.config.kind === 'archive_music' ? toMusicArchiveForm(reference.config.archive_music) : null;
  const canIncludeExtras = archive && allowsTargetExtras(step, triggers) && archiveTargets(archive, directory).length > 0;
  const detailsId = `plan-step-${id}`;

  useLayoutEffect(() => {
    if (!focused) return;
    header.current?.focus();
    header.current?.scrollIntoView?.({ block: 'center' });
  }, [focused, focusKey]);

  useLayoutEffect(() => {
    if (!moveDirection.current) return;
    const direction = index === 0 ? 'down' : index === total - 1 ? 'up' : moveDirection.current;
    moveDirection.current = null;
    const target = direction === 'up' ? moveUp.current : moveDown.current;
    (target ?? header.current)?.focus();
  }, [index, total]);

  function move(direction: 'up' | 'down') {
    moveDirection.current = direction;
    onMove(id, direction === 'up' ? index - 1 : index + 1);
  }

  function startDrag(event: DragEvent) {
    event.dataTransfer.setData('text/plain', id);
    event.dataTransfer.effectAllowed = 'move';
    onDrag(id);
  }

  return (
    <li className={classes.step} data-dragging={dragId === id || undefined} data-focused={focused || undefined}
      onDragOver={(event) => {
        if (dragId === null) return;
        event.preventDefault();
        event.dataTransfer.dropEffect = 'move';
      }} onDrop={(event) => {
        if (dragId === null) return;
        event.preventDefault();
        onMove(dragId, index);
        onDrag(null);
      }}>
      <div className={classes.stepHeader}>
        <span className={classes.dragHandle} draggable onDragStart={startDrag} onDragEnd={() => onDrag(null)}
          role="img" aria-label={t('plans.dragStep', { position })}><IconGripVertical size={18} aria-hidden /></span>
        <UnstyledButton className={classes.stepToggle} ref={header} onClick={onToggle} aria-expanded={expanded}
          aria-controls={detailsId} data-autofocus={focused || undefined}>
          <span>{t('plans.stepPosition', { position, task: t(`jobKind.${kind}`) })}</span>
          <IconChevronDown size={16} aria-hidden />
        </UnstyledButton>
        <Group gap={2} className={classes.stepActions}>
          <ActionIcon ref={moveUp} variant="subtle" color="gray" aria-label={t('plans.moveStepUp', { position })}
            disabled={index === 0} onClick={() => move('up')}><IconArrowUp size={16} /></ActionIcon>
          <ActionIcon ref={moveDown} variant="subtle" color="gray" aria-label={t('plans.moveStepDown', { position })}
            disabled={index === total - 1} onClick={() => move('down')}><IconArrowDown size={16} /></ActionIcon>
          <ActionIcon variant="subtle" color="red" aria-label={t('plans.removeStep', { position })}
            onClick={onRemove}><IconTrash size={16} /></ActionIcon>
        </Group>
      </div>
      <Stack gap="xs" className={classes.stepSummary}>
        <Text size="xs" c="var(--md-ink-muted)">
          {t(`plans.modes.${mode}`)}
          {task.kind === 'inline' ? <> · {t('plans.independent')}</> : null}
          {task.kind === 'rule' ? <> · {t('plans.rule')}{reference ? <> · <bdi>{reference.name}</bdi></> : null}</> : null}
        </Text>
        {task.kind === 'rule' && !reference && rules ? <Text size="sm" c="red" role="alert">{t('plans.ruleMissing')}</Text> : null}
        {reference ? <RuleSummary config={reference.config} showWarnings={false} /> : null}
        {task.kind === 'inline' ? <RuleFormSummary form={task.form} catalogs={catalogs} showWarnings={false} /> : null}
        {canIncludeExtras && step.include_target_extras ? <Text size="xs">{t('plans.targetExtras')}</Text> : null}
      </Stack>
      <div id={detailsId} hidden={!expanded}>
        {expanded ? (
          <Stack className={classes.stepFields} gap="sm">
            {options.length > 1 ? (
              <NativeSelect label={t('plans.mode')} value={mode} data={options.map((value) => ({ value, label: t(`plans.modes.${value}`) }))}
                onChange={(event) => {
                  const next = options.find((value) => value === event.currentTarget.value);
                  if (next) onChange({ ...step, mode: next });
                }} />
            ) : null}
            {canIncludeExtras ? <Switch label={t('plans.targetExtras')} checked={step.include_target_extras}
              onChange={(event) => onChange({ ...step, include_target_extras: event.currentTarget.checked })} /> : null}
            {task.kind !== 'scan' && (matching.length > 0 || task.kind === 'rule') ? (
              <NativeSelect label={t('plans.chooseRule')} value={task.kind === 'rule' ? task.rule_id : ''}
                onChange={(event) => {
                  const rule = matching.find(({ id }) => id === event.currentTarget.value);
                  if (rule) onChange({ ...step, task: { kind: 'rule', rule_id: rule.id, task_kind: rule.config.kind } });
                }}>
                <option value="" disabled>{t('plans.independent')}</option>
                {task.kind === 'rule' && !reference ? <option value={task.rule_id} disabled>{task.rule_id}</option> : null}
                {matching.map((rule) => <option key={rule.id} value={rule.id}>{rule.name}</option>)}
              </NativeSelect>
            ) : null}
            {task.kind === 'rule' ? (
              <>
                <Text size="sm">{t('plans.ruleFollowing')}</Text>
                {reference ? <Group gap="xs">
                  <Button variant="default" size="compact-sm" onClick={(event) => onEditRule(reference, event.currentTarget)}>{t('plans.editOriginal')}</Button>
                  <Button variant="default" size="compact-sm" onClick={() => onConvertRule(reference, id)}>{t('plans.convert')}</Button>
                </Group> : null}
                {!reference && (kind === 'tag' || kind === 'cleanup_scan' || kind === 'archive_music') ? (
                  <Button variant="default" size="compact-sm" onClick={() => onChange({ ...step, task: { kind: 'inline', form: newRuleForm(kind) } })}>{t('plans.independent')}</Button>
                ) : null}
              </>
            ) : null}
            {task.kind === 'inline' ? (
              <>
                <RuleFields form={task.form} onChange={(form) => onChange({ ...step, task: { kind: 'inline', form } })}
                  catalogs={catalogs} directory={directory} showErrors={showErrors} />
                {config?.task.kind === 'inline' ? <Group><Button variant="default" size="compact-sm"
                  onClick={(event) => { if (config.task.kind === 'inline') onSaveCopy(config.task.config, event.currentTarget); }}>{t('rules.saveAs')}</Button></Group> : null}
              </>
            ) : null}
          </Stack>
        ) : null}
      </div>
      {showErrors && !config ? <Alert color="red" role="alert" className={classes.stepSummary}>{t('plans.invalidStep')}</Alert> : null}
    </li>
  );
}
