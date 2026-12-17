import { Alert, Button, Group, Menu, Stack, Switch, Text, TextInput, Title } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { IconPlus } from '@tabler/icons-react';
import { useMutation } from '@tanstack/react-query';
import { AnimatePresence, motion, useIsPresent } from 'motion/react';
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode, type Ref } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { AutomationPlan, Job, RuleConfig, Source, TaskRule } from '../../api/types';
import { MotionModal as Modal } from '../../app/MotionModal';
import { MotionListItem } from '../../app/MotionListItem';
import { useCatalogs } from '../refinement/queries';
import { SaveRuleCopy } from '../rules/RuleCopy';
import { RuleEditor } from '../rules/RuleEditor';
import { isRuleNameValid, newRuleForm } from '../rules/form';
import { ruleError, useRules } from '../rules/queries';
import { AffectedRunsNotice, type AutomationNotice } from './AffectedRunsNotice';
import { validFileTrigger } from './fileEventForm';
import { clearUnusedTargetExtras, hasPlanDraftChanges, moveFileTrigger, moveItem, newFileTrigger, newScanAddedTrigger, newScheduleTrigger, newStep,
  pauseReason, planConfig, planDraft, stepConfig, stepKinds,
  withoutStep, type StepDraft, type TriggerDraft } from './form';
import { PlanFileTriggerCard } from './PlanFileTriggerCard';
import { PlanScanAddedCard } from './PlanScanAddedCard';
import { PlanScheduleCard } from './PlanScheduleCard';
import { PlanStepCard } from './PlanStepCard';
import { PlanWarnings } from './PlanWarnings';
import { sourceFolderLabel } from './labels';
import { sourceError, useRunPlanTrigger, useSaveSource } from './queries';
import classes from './SourcesPanel.module.css';

function PlanTriggerRow({ ref, children }: { ref?: Ref<HTMLLIElement>; children: ReactNode }) {
  const present = useIsPresent();
  return <MotionListItem ref={ref} className={classes.trigger}>{present ? children : null}</MotionListItem>;
}

interface Props {
  source: Source;
  currentSource?: Source;
  original?: AutomationPlan;
  focusStepId?: string;
  focusKey?: string;
  onClose: () => void;
  onSaved: (notice: AutomationNotice) => void;
  onJobStarted: (job: Job) => void;
}

type RuleDialog = { action: 'copy'; config: RuleConfig } | { action: 'edit'; rule: TaskRule };

const EditorScroll = motion.create(Stack);

export function PlanEditor({ source, currentSource, original, focusStepId, focusKey, onClose, onSaved, onJobStarted }: Props) {
  const { t } = useTranslation();
  const api = useApi();
  const fullScreen = useMediaQuery('(width < 48em)', false, { getInitialValueInEffect: false });
  const [saved] = useState(() => planDraft(original));
  const [draft, setDraft] = useState(saved);
  const [expanded, setExpanded] = useState(() => new Set(focusStepId ? [focusStepId] : []));
  const [expandedFiles, setExpandedFiles] = useState(new Set<string>());
  const [stepDragId, setStepDragId] = useState<string | null>(null);
  const [fileDragId, setFileDragId] = useState<string | null>(null);
  const [fileFocus, setFileFocus] = useState<{ id: string; request: number } | null>(null);
  const [attempted, setAttempted] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [ruleDialog, setRuleDialog] = useState<RuleDialog | null>(null);
  const [notice, setNotice] = useState<AutomationNotice | null>(null);
  const ruleDialogTrigger = useRef<HTMLButtonElement>(null);
  const nameInput = useRef<HTMLInputElement>(null);
  const addFileButton = useRef<HTMLButtonElement>(null);
  const addScheduleButton = useRef<HTMLButtonElement>(null);
  const addScanButton = useRef<HTMLButtonElement>(null);
  const restoreTriggerFocus = useRef<HTMLButtonElement | null>(null);

  const rules = useRules();
  const catalogs = useCatalogs();
  const save = useSaveSource(source);
  const run = useRunPlanTrigger(source, draft.id, onJobStarted);
  const reload = useMutation({
    mutationFn: (id: string) => api.getRule(id),
    onSuccess: (rule) => {
      setRuleDialog({ action: 'edit', rule });
      void rules.refetch();
    },
  });
  const convert = useMutation({
    mutationFn: async ({ rule, stepId }: { rule: TaskRule; stepId: string }) => {
      const latest = await api.getRule(rule.id);
      if (latest.config.kind !== rule.config.kind) throw new Error('Unexpected rule type');
      return { stepId, config: latest.config };
    },
    onSuccess: ({ stepId, config }) => {
      setDraft((current) => ({ ...current, steps: current.steps.map((step) => step.id === stepId ? {
        ...step, task: { kind: 'inline', form: newRuleForm(config.kind, config), savedConfig: config },
      } : step) }));
    },
  });
  const busy = save.isPending || run.isPending || convert.isPending;
  const folderEnabled = currentSource?.config.enabled ?? source.config.enabled;
  const reason = pauseReason(folderEnabled, draft.enabled);
  const sourceCurrent = currentSource?.revision === source.revision;
  const dirty = hasPlanDraftChanges(draft, saved);
  const hasSchedule = draft.triggers.some(({ kind }) => kind === 'schedule');
  const hasScanEvent = draft.triggers.some(({ kind }) => kind === 'scan_added');
  const fileTriggers = draft.triggers.filter((trigger) => trigger.kind === 'files');
  const stepOrder = JSON.stringify(draft.steps.map(({ id }) => id));
  const fileTriggerOrder = JSON.stringify(fileTriggers.map(({ id }) => id));
  const otherTriggers = draft.triggers.filter((trigger) => trigger.kind !== 'files');
  const triggerPositions = { schedule: 0, scan_added: 0 };
  const canRunSavedPlan = original !== undefined && sourceCurrent && !dirty && !ruleDialog;
  const directory = source.config.directory;

  useEffect(() => {
    if (focusStepId) setExpanded((current) => new Set(current).add(focusStepId));
  }, [focusKey, focusStepId]);

  useLayoutEffect(() => {
    if (ruleDialog || !ruleDialogTrigger.current) return;
    const trigger = ruleDialogTrigger.current;
    ruleDialogTrigger.current = null;
    (trigger.isConnected && !trigger.disabled ? trigger : nameInput.current)?.focus();
  }, [ruleDialog]);

  function openRuleDialog(dialog: RuleDialog, trigger: HTMLButtonElement) {
    ruleDialogTrigger.current = trigger;
    reload.reset();
    setRuleDialog(dialog);
  }

  function closeRuleDialog() {
    setRuleDialog(null);
  }

  function savePlan(remove = false) {
    if (busy) return;
    const existing = source.config.plans ?? [];
    const plan = remove ? null : planConfig(draft, catalogs.data, directory);
    if (!remove && !plan) {
      setAttempted(true);
      setExpanded((current) => {
        const invalid = draft.steps.filter((step) => !stepConfig(step, draft.triggers, catalogs.data, directory));
        return new Set([...current, ...invalid.map(({ id }) => id)]);
      });
      const invalidFiles = fileTriggers.filter(({ files }) => !validFileTrigger(files));
      if (invalidFiles.length > 0) {
        setExpandedFiles((current) => new Set([...current, ...invalidFiles.map(({ id }) => id)]));
        focusFileTrigger(invalidFiles[0]!.id);
      }
      return;
    }
    let plans: AutomationPlan[];
    if (!plan) plans = existing.filter(({ id }) => id !== draft.id);
    else if (original) plans = existing.map((entry) => entry.id === plan.id ? plan : entry);
    else plans = [...existing, plan];
    save.mutate({ ...source.config, plans }, {
      onSuccess: ({ affected_runs }) => onSaved({ message: remove ? 'plans.deleted' : 'plans.saved', affectedRuns: affected_runs }),
    });
  }

  function editStep(next: StepDraft) {
    setDraft((current) => clearUnusedTargetExtras({
      ...current, steps: current.steps.map((step) => step.id === next.id ? next : step),
    }));
  }

  function reorderStep(id: string, to: number) {
    if (busy) return;
    setDraft((current) => ({ ...current, steps: moveItem(current.steps, current.steps.findIndex((step) => step.id === id), to) }));
  }

  function reorderFileTrigger(id: string, to: number) {
    if (busy) return;
    setDraft((current) => ({ ...current, triggers: moveFileTrigger(current.triggers, id, to) }));
  }

  function focusFileTrigger(id: string) {
    setFileFocus((current) => ({ id, request: (current?.request ?? 0) + 1 }));
  }

  function editTrigger(next: TriggerDraft) {
    setDraft((current) => clearUnusedTargetExtras({
      ...current, triggers: current.triggers.map((trigger) => trigger.id === next.id ? next : trigger),
    }));
  }

  function addTrigger(trigger: TriggerDraft) {
    setDraft((current) => {
      if (trigger.kind === 'scan_added' && current.triggers.some(({ kind }) => kind === 'scan_added')) return current;
      return { ...current, triggers: [...current.triggers, trigger] };
    });
    if (trigger.kind === 'files') {
      setExpandedFiles((current) => new Set(current).add(trigger.id));
      focusFileTrigger(trigger.id);
    }
  }

  function removeTrigger(id: string) {
    setDraft((current) => clearUnusedTargetExtras({ ...current, triggers: current.triggers.filter((trigger) => trigger.id !== id) }));
  }

  useLayoutEffect(() => {
    restoreTriggerFocus.current?.focus({ preventScroll: true });
    restoreTriggerFocus.current = null;
  }, [draft.triggers]);

  function close() {
    if (!deleting) {
      onClose();
      return;
    }
    save.reset();
    setDeleting(false);
  }

  return (
    <>
      <Modal opened onClose={close} centered size="xl" fullScreen={fullScreen}
        closeOnEscape={!busy && !ruleDialog} closeOnClickOutside={false}
        title={t(original ? 'plans.edit' : 'plans.add')}
        closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: busy || Boolean(ruleDialog) }}
        classNames={{ content: classes.editorContent, body: classes.editorBody }}>
        <EditorScroll className={classes.editorScroll} gap="md" layoutScroll>
          <Text className={classes.path} size="sm" c="var(--md-ink-muted)"><bdi>{sourceFolderLabel(t, directory)}</bdi></Text>
          {notice ? <AffectedRunsNotice notice={notice} preserveDraft={dirty} onClose={() => setNotice(null)} /> : null}
          {!sourceCurrent ? <Alert color="yellow" role="alert">{t('sources.form.conflict')}</Alert> : null}
          <fieldset className={classes.fields} disabled={busy || deleting}>
            <Stack gap="md">
              <TextInput ref={nameInput} label={t('plans.name')} value={draft.name} required data-autofocus={focusStepId === undefined || undefined}
                error={attempted && !isRuleNameValid(draft.name.trim()) ? t('plans.nameRequired') : undefined}
                onChange={(event) => {
                  const name = event.currentTarget.value;
                  setDraft((current) => ({ ...current, name }));
                }} />
              <Switch label={t('plans.enabled')} aria-label={t('plans.enabled')}
                description={reason ? t(`sources.status.${reason}`) : t('folderAutomation.pauseHint')}
                checked={draft.enabled} onChange={(event) => {
                  const enabled = event.currentTarget.checked;
                  setDraft((current) => ({ ...current, enabled }));
                }} />
              <section aria-labelledby="plan-steps-heading">
                <Stack gap="xs">
                  <Group justify="space-between">
                    <Title order={3} size="h5" id="plan-steps-heading">{t('plans.steps')}</Title>
                    <Menu position="bottom-end" withinPortal={false}>
                      <Menu.Target><Button variant="light" size="compact-sm" leftSection={<IconPlus size={15} />}>{t('plans.addStep')}</Button></Menu.Target>
                      <Menu.Dropdown>
                        {stepKinds.map((kind) => <Menu.Item key={kind} onClick={() => {
                          const step = newStep(kind);
                          setDraft((current) => ({ ...current, steps: [...current.steps, step] }));
                          setExpanded((current) => new Set(current).add(step.id));
                        }}>{t(`jobKind.${kind}`)}</Menu.Item>)}
                      </Menu.Dropdown>
                    </Menu>
                  </Group>
                  <Text size="sm" c="var(--md-ink-muted)">{t('plans.stepsHint')}</Text>
                  {rules.isError ? <Group gap="xs"><Text size="sm" c="red">{t('rules.loadFailed')}</Text>
                    <Button variant="subtle" size="compact-sm" onClick={() => void rules.refetch()}>{t('sources.retry')}</Button></Group> : null}
                  {convert.error ? <Alert color="red" role="alert">{ruleError(t, convert.error)}</Alert> : null}
                  {attempted && draft.steps.length === 0 ? <Text size="sm" c="red" role="alert">{t('plans.stepRequired')}</Text> : null}
                  <ol className={classes.editList} role="list">
                    <AnimatePresence initial={false} mode="popLayout">
                      {draft.steps.map((step, index) => (
                        <PlanStepCard key={step.id} step={step} triggers={draft.triggers} index={index} total={draft.steps.length}
                          layoutDependency={stepOrder} directory={directory}
                          catalogs={catalogs.data} rules={rules.data} expanded={expanded.has(step.id)} focused={focusStepId === step.id}
                          focusKey={focusKey} dragId={stepDragId} onDrag={setStepDragId} showErrors={attempted} onChange={editStep} onMove={reorderStep}
                          onToggle={() => setExpanded((current) => {
                            const next = new Set(current);
                            if (next.has(step.id)) next.delete(step.id);
                            else next.add(step.id);
                            return next;
                          })} onRemove={() => setDraft((current) => withoutStep(current, step.id))}
                          onSaveCopy={(config, trigger) => openRuleDialog({ action: 'copy', config }, trigger)}
                          onEditRule={(rule, trigger) => openRuleDialog({ action: 'edit', rule }, trigger)}
                          onConvertRule={(rule, stepId) => convert.mutate({ rule, stepId })} />
                      ))}
                    </AnimatePresence>
                  </ol>
                </Stack>
              </section>
              <section aria-labelledby="plan-triggers-heading">
                <Stack gap="xs">
                  <Group justify="space-between">
                    <Title order={3} size="h5" id="plan-triggers-heading">{t('plans.triggers')}</Title>
                    <Group gap="xs" className={classes.triggerActions}>
                      <Button ref={addScheduleButton} variant="light" size="compact-sm" leftSection={<IconPlus size={15} />}
                        onClick={() => addTrigger(newScheduleTrigger())}>{t('plans.addSchedule')}</Button>
                      <Button ref={addScanButton} variant="default" size="compact-sm" leftSection={<IconPlus size={15} />} disabled={hasScanEvent}
                        onClick={() => addTrigger(newScanAddedTrigger())}>{t('plans.scanAdded.add')}</Button>
                    </Group>
                  </Group>
                  {draft.triggers.length === 0 ? <Text size="sm" c="var(--md-ink-muted)">{t('plans.noTriggers')}</Text> : null}
                  <ul className={classes.editList} role="list">
                    <AnimatePresence initial={false} mode="popLayout">
                      {otherTriggers.map((trigger) => {
                        const position = ++triggerPositions[trigger.kind];
                        const reason = pauseReason(folderEnabled, draft.enabled, trigger.enabled);
                        const onRemove = () => {
                          restoreTriggerFocus.current = trigger.kind === 'scan_added' ? addScanButton.current : addScheduleButton.current;
                          removeTrigger(trigger.id);
                        };
                        return (
                          <PlanTriggerRow key={trigger.id}>
                            {trigger.kind === 'scan_added' ? (
                              <PlanScanAddedCard trigger={trigger} position={position} steps={draft.steps}
                                reason={reason} onChange={editTrigger} onRemove={onRemove} />
                            ) : (
                              <PlanScheduleCard trigger={trigger} position={position} steps={draft.steps}
                                reason={reason} offerRun={canRunSavedPlan}
                                running={run.isPending && run.variables === trigger.id} error={run.variables === trigger.id ? run.error : null}
                                showErrors={attempted} onChange={editTrigger} onRemove={onRemove}
                                onRun={() => { if (!busy && !deleting && canRunSavedPlan && !reason) run.mutate(trigger.id); }} />
                            )}
                          </PlanTriggerRow>
                        );
                      })}
                    </AnimatePresence>
                  </ul>
                  <section aria-labelledby="plan-file-triggers-heading" className={classes.fileTriggers}>
                    <Stack gap="xs">
                      <Group justify="space-between">
                        <Title order={4} size="h6" id="plan-file-triggers-heading">{t('fileEvents.title')}</Title>
                        <Button ref={addFileButton} variant="light" size="compact-sm" leftSection={<IconPlus size={15} />}
                          className={classes.wrapButton} onClick={() => addTrigger(newFileTrigger())}>{t('fileEvents.add')}</Button>
                      </Group>
                      {fileTriggers.length > 0 ? <Text size="sm" c="var(--md-ink-muted)">{t('fileEvents.priorityHint')}</Text> : null}
                      <ol className={classes.editList} role="list">
                        <AnimatePresence initial={false} mode="popLayout">
                          {fileTriggers.map((trigger, index) => (
                            <PlanFileTriggerCard key={trigger.id} trigger={trigger} index={index} total={fileTriggers.length} layoutDependency={fileTriggerOrder}
                              steps={draft.steps} reason={pauseReason(folderEnabled, draft.enabled, trigger.enabled)}
                              expanded={expandedFiles.has(trigger.id)} focusKey={fileFocus?.id === trigger.id ? String(fileFocus.request) : undefined}
                              dragId={fileDragId} onDrag={setFileDragId} showErrors={attempted} onChange={editTrigger} onMove={reorderFileTrigger}
                              onToggle={() => setExpandedFiles((current) => {
                                const next = new Set(current);
                                if (next.has(trigger.id)) next.delete(trigger.id);
                                else next.add(trigger.id);
                                return next;
                              })} onRemove={() => {
                                removeTrigger(trigger.id);
                                setExpandedFiles((current) => new Set([...current].filter((id) => id !== trigger.id)));
                                const next = fileTriggers[index + 1] ?? fileTriggers[index - 1];
                                if (next) focusFileTrigger(next.id);
                                else addFileButton.current?.focus();
                              }} />
                          ))}
                        </AnimatePresence>
                      </ol>
                    </Stack>
                  </section>
                </Stack>
              </section>
            </Stack>
          </fieldset>
        </EditorScroll>
        <Stack component="footer" className={classes.planFooter} gap="xs">
          <PlanWarnings steps={draft.steps} rules={rules.data} />
          {dirty && (hasSchedule || saved.triggers.some(({ kind }) => kind === 'schedule')) ? (
            <Text role="status" size="xs" c="var(--md-ink-muted)">{t('sources.savedTriggerOnly')}</Text>
          ) : null}
          {save.error || deleting ? <Stack className={classes.planFeedback} gap="xs">
            {save.error ? <Alert color="red" role="alert">{sourceError(t, save.error, 'sources.form.saveFailed')}</Alert> : null}
            {deleting ? <Text size="sm">{t('plans.deleteWithTriggersConfirm', { name: original?.name })}</Text> : null}
          </Stack> : null}
          <Group gap="xs" justify={original && !deleting ? 'space-between' : 'flex-end'}>
            {original && !deleting ? <Button variant="subtle" color="red" disabled={busy} onClick={() => setDeleting(true)}>{t('plans.delete')}</Button> : null}
            <Group gap="xs">
              <Button variant="default" disabled={busy} onClick={close}>
                {t('controls.cancel')}
              </Button>
              {deleting ? <Button color="red" loading={save.isPending} disabled={busy} onClick={() => savePlan(true)}>{t('plans.delete')}</Button>
                : <Button loading={save.isPending} disabled={busy} onClick={() => savePlan()}>{t('plans.save')}</Button>}
            </Group>
          </Group>
        </Stack>
      </Modal>
      {ruleDialog?.action === 'copy' ? <SaveRuleCopy config={ruleDialog.config} returnFocus={false} onClose={closeRuleDialog} onSaved={() => {
        closeRuleDialog();
        setNotice({ message: 'rules.saved', affectedRuns: [] });
      }} /> : null}
      {ruleDialog?.action === 'edit' ? <RuleEditor key={`${ruleDialog.rule.id}/${ruleDialog.rule.version}`} original={ruleDialog.rule}
        reload={reload} onClose={closeRuleDialog} onReferenceNavigate={() => {
          ruleDialogTrigger.current = null;
          closeRuleDialog();
        }} onSaved={(affectedRuns) => {
          closeRuleDialog();
          setNotice({ message: 'rules.saved', affectedRuns });
        }} /> : null}
    </>
  );
}
