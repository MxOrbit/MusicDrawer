import type { Catalog } from '../../api/refinement';
import type { AutomationPlan, PlanStep, PlanTrigger, RuleConfig, StepMode, StepTask, TaskRule } from '../../api/types';
import { isRuleNameValid, newRuleForm, ruleConfig, ruleKinds, type RuleForm } from '../rules/form';
import { newSchedule, scheduleDraft, scheduleDraftValues, toSchedule, type ScheduleDraft } from './scheduleForm';

export const DEFAULT_GRACE_SECONDS = 300;
export const MAX_GRACE_SECONDS = 4_294_967_295;
export const stepKinds = ['scan', ...ruleKinds] as const;
type StepKind = (typeof stepKinds)[number];

const modes: Record<StepKind, readonly StepMode[]> = {
  scan: ['whole_directory'],
  tag: ['incremental', 'whole_directory', 'imported'],
  archive_music: ['database', 'scan', 'full'],
  cleanup_scan: ['whole_directory'],
};

type StepDraftTask =
  | { kind: 'scan' }
  | Extract<StepTask, { kind: 'rule' }>
  | { kind: 'inline'; form: RuleForm; savedConfig?: RuleConfig };

export interface StepDraft {
  id: string;
  task: StepDraftTask;
  mode: StepMode;
  include_target_extras: boolean;
}

export interface ScheduleTriggerDraft {
  kind: 'schedule';
  id: string;
  enabled: boolean;
  schedule: ScheduleDraft;
  overrides: { step_id: string; mode: StepMode }[];
}

export interface ScanAddedTriggerDraft {
  kind: 'scan_added';
  id: string;
  enabled: boolean;
}

export type TriggerDraft = ScheduleTriggerDraft | ScanAddedTriggerDraft;

export interface PlanDraft {
  id: string;
  name: string;
  enabled: boolean;
  steps: StepDraft[];
  triggers: TriggerDraft[];
}

function newId() {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
}

export function taskKind(task: StepTask | StepDraftTask) {
  if (task.kind === 'rule') return task.task_kind;
  if (task.kind === 'inline') return 'form' in task ? task.form.kind : task.config.kind;
  return task.kind;
}

export function referencedRule(task: StepDraftTask, rules?: readonly TaskRule[]) {
  if (task.kind === 'rule') return rules?.find(({ id, config }) => id === task.rule_id && config.kind === task.task_kind);
  return undefined;
}

export function stepModes(task: StepTask | StepDraftTask): readonly StepMode[] {
  const kind = taskKind(task);
  return isStepKind(kind) ? modes[kind] : [];
}

function isStepKind(kind: string): kind is StepKind {
  return stepKinds.some((entry) => entry === kind);
}

export function newStep(kind: StepKind): StepDraft {
  return {
    id: newId(),
    task: kind === 'scan' ? { kind } : { kind: 'inline', form: newRuleForm(kind) },
    mode: modes[kind][0]!,
    include_target_extras: false,
  };
}

export function newScheduleTrigger(): ScheduleTriggerDraft {
  return { kind: 'schedule', id: newId(), enabled: true, schedule: newSchedule('daily'), overrides: [] };
}

export function newScanAddedTrigger(): ScanAddedTriggerDraft {
  return { kind: 'scan_added', id: newId(), enabled: true };
}

export function planDraft(plan?: AutomationPlan): PlanDraft {
  if (!plan) return { id: newId(), name: '', enabled: true, steps: [newStep('scan')], triggers: [] };
  const { id, name, enabled = true, steps, triggers = [] } = plan;
  return clearUnusedTargetExtras({
    id, name, enabled,
    steps: steps.map(({ id, mode, include_target_extras = false, task }): StepDraft => {
      if (task.kind === 'scan') return { id, mode, include_target_extras, task };
      if (task.kind === 'inline') {
        return { id, mode, include_target_extras, task: { kind: 'inline', form: newRuleForm(task.config.kind, task.config), savedConfig: task.config } };
      }
      return { id, mode, include_target_extras, task };
    }),
    triggers: triggers.map(({ id, enabled = true, schedule, event, overrides = [] }): TriggerDraft => {
      if (event === 'scan_added') return { kind: 'scan_added', id, enabled };
      if (!schedule) throw new Error('Plan trigger is missing its schedule or event');
      return { kind: 'schedule', id, enabled, schedule: scheduleDraft(schedule), overrides };
    }),
  });
}

export function allowsTargetExtras(step: StepDraft, triggers: readonly TriggerDraft[]): boolean {
  return taskKind(step.task) === 'archive_music' && (step.mode === 'scan'
    || triggers.some((trigger) => trigger.kind === 'schedule'
      && trigger.overrides.some(({ step_id, mode }) => step_id === step.id && mode === 'scan')));
}

export function clearUnusedTargetExtras(plan: PlanDraft): PlanDraft {
  return {
    ...plan,
    steps: plan.steps.map((step) => step.include_target_extras && !allowsTargetExtras(step, plan.triggers)
      ? { ...step, include_target_extras: false } : step),
  };
}

export function stepConfig(step: StepDraft, triggers: readonly TriggerDraft[], catalogs: readonly Catalog[] | undefined, directory: string): PlanStep | null {
  const { id, mode, task } = step;
  const include_target_extras = step.include_target_extras && allowsTargetExtras(step, triggers);
  const base = { id, mode, include_target_extras };
  if (task.kind !== 'inline') return { ...base, task };
  const config = task.savedConfig ?? ruleConfig(task.form, catalogs, directory);
  return config && { ...base, task: { kind: 'inline', config } };
}

export function triggerConfig(trigger: TriggerDraft): PlanTrigger | null {
  const { id, enabled } = trigger;
  if (trigger.kind === 'scan_added') return { id, enabled, event: 'scan_added', overrides: [] };
  const schedule = toSchedule(trigger.schedule);
  return schedule && { id, enabled, schedule, overrides: trigger.overrides };
}

export function planConfig(draft: PlanDraft, catalogs: readonly Catalog[] | undefined, directory: string): AutomationPlan | null {
  const name = draft.name.trim();
  if (!isRuleNameValid(name) || draft.steps.length === 0) return null;
  const steps = draft.steps.map((entry) => stepConfig(entry, draft.triggers, catalogs, directory));
  const triggers = draft.triggers.map(triggerConfig);
  if (steps.some((step) => step === null) || triggers.some((trigger) => trigger === null)) return null;
  return { id: draft.id, name, enabled: draft.enabled, steps: steps.filter((step) => step !== null), triggers: triggers.filter((trigger) => trigger !== null) };
}

export function moveStep<T>(steps: readonly T[], from: number, to: number): T[] {
  const next = [...steps];
  if (from < 0 || from >= next.length || to < 0 || to >= next.length || from === to) return next;
  const [step] = next.splice(from, 1);
  next.splice(to, 0, step!);
  return next;
}

export function withoutStep(plan: PlanDraft, id: string): PlanDraft {
  return {
    ...plan,
    steps: plan.steps.filter((step) => step.id !== id),
    triggers: plan.triggers.map((trigger) => trigger.kind === 'schedule'
      ? { ...trigger, overrides: trigger.overrides.filter(({ step_id }) => step_id !== id) }
      : trigger),
  };
}

export function pauseReason(folderEnabled = true, planEnabled = true, triggerEnabled = true) {
  if (!folderEnabled) return 'directory';
  if (!planEnabled) return 'plan';
  if (!triggerEnabled) return 'trigger';
  return undefined;
}

function planDraftValues({ id, name, enabled, steps, triggers }: PlanDraft) {
  return {
    id, name, enabled,
    steps: steps.map(({ task, ...step }) => ({ ...step, task: task.kind === 'inline' ? task.form : task })),
    triggers: triggers.map((trigger) => {
      if (trigger.kind === 'scan_added') return trigger;
      const { schedule, overrides, ...identity } = trigger;
      return {
        ...identity,
        schedule: scheduleDraftValues(schedule),
        overrides: [...overrides].sort((left, right) => left.step_id.localeCompare(right.step_id)),
      };
    }),
  };
}

export function hasPlanDraftChanges(current: PlanDraft, saved: PlanDraft) {
  return current !== saved && JSON.stringify(planDraftValues(current)) !== JSON.stringify(planDraftValues(saved));
}
