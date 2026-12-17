import { Button, Chip, NativeSelect, Text } from '@mantine/core';
import { useDebouncedCallback } from '@mantine/hooks';
import { useEffect, useRef, useState, type MouseEvent, type PointerEvent, type Ref } from 'react';
import { useTranslation } from 'react-i18next';
import type { Job, JobOutcome, JobOutcomeCount, ReasonCounts } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { filterReasonsFor, reasonLabel } from './labels';
import {
  applicableOutcomes, ISSUE_OUTCOMES, orderedOutcomes, OUTCOME_COLORS, outcomeLabel, sameOutcomes, type IssueOutcome, type OutcomeChoice,
} from './outcomes';
import classes from '../pages/Page.module.css';
import chipClasses from './OutcomeFilter.module.css';

const TOUCH_TARGET = 32;
/** How long a mouse click waits for a second click before it changes the list. */
const DOUBLE_CLICK_WINDOW_MS = 500;

type Outcomes = Exclude<OutcomeChoice, null>;

/** A mouse selection that waits for a possible second click. It only counts while the `outcomes` prop is still `from`. */
interface Preview {
  from: Outcomes;
  next: readonly JobOutcome[];
}

/** The first mouse press of a chip and the selection it started from, which a following double click needs. */
interface Gesture {
  outcome: JobOutcome;
  baseline: readonly JobOutcome[];
  from: Outcomes;
  /** The selection the first click asked for, once known. */
  next?: readonly JobOutcome[];
}

export interface OutcomeFilterProps {
  job: Job;
  /** The result types the list shows. Empty shows none, `'all'` shows every type. */
  outcomes: Outcomes;
  /** Results per type for the whole job. Unknown until the server answers. */
  counts: readonly JobOutcomeCount[] | undefined;
  reason: string;
  reasonCounts?: ReasonCounts;
  reasonRef?: Ref<HTMLSelectElement>;
  hasBusyTimeouts?: boolean;
  onOutcomes: (outcomes: JobOutcome[]) => void;
  onIssue: (outcome: IssueOutcome | null) => void;
  onPendingChange: (pending: boolean) => void;
  /** Shows every result type of the job, also types that appear later. The reason goes too, because it would still hide rows. */
  onShowAll: () => void;
  onReason: (reason: string) => void;
}

/** Which result types of a job the list shows. Every type is its own checkbox, so any mix can be chosen. */
export function OutcomeFilter({ job, outcomes, counts, reason, reasonCounts, reasonRef, hasBusyTimeouts, onOutcomes, onIssue, onPendingChange, onShowAll, onReason }: OutcomeFilterProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const perOutcome = new Map(counts?.map(({ outcome, count }) => [outcome, count]));
  if (job.kind === 'archive_music') {
    perOutcome.set('missing_tags', reasonCounts?.missing_tags ?? job.missing_tags);
  }
  const countFor = (outcome: JobOutcome) => {
    const count = perOutcome.get(outcome);
    return count === undefined && counts === undefined ? '—' : format.number(count ?? 0);
  };
  const total = counts?.reduce((sum, { count }) => sum + count, 0);
  const offered = applicableOutcomes(job.kind, counts);
  const checked = outcomes === 'all' ? offered : offered.filter((outcome) => outcomes.includes(outcome));
  const [preview, setPreview] = useState<Preview | null>(null);
  const gesture = useRef<Gesture | null>(null);
  const mouseActivation = useRef(false);
  const shown = preview?.from === outcomes ? preview.next : checked;
  const pending = preview?.from === outcomes && !sameOutcomes(shown, checked);
  useEffect(() => {
    if (!pending) return;
    onPendingChange(true);
    return () => onPendingChange(false);
  }, [pending, onPendingChange]);
  const allOn = reason === '' && offered.every((outcome) => shown.includes(outcome));
  const issue = outcomes !== 'all' && outcomes.length === 1
    ? ISSUE_OUTCOMES.find((outcome) => outcome === outcomes[0]) : undefined;
  const recorded = Object.entries(reasonCounts ?? {})
    // Tagging already has an outcome chip for results with no data.
    .filter(([code, count]) => code !== 'tag_no_data' && count > 0)
    .map(([code]) => code);
  const offeredReasons = job.kind === 'scan'
    ? hasBusyTimeouts ? ['file_busy_timeout'] : []
    : filterReasonsFor(job.kind);
  // Counts arrive separately. Keep the existing options at the same positions when they do.
  const reasons = [...new Set([...offeredReasons, ...recorded, ...(reason ? [reason] : [])])];

  const commit = (from: Outcomes, next: readonly JobOutcome[]) => {
    setPreview(null);
    if (from !== outcomes || sameOutcomes(next, checked)) return;
    onOutcomes(orderedOutcomes([...next]));
  };
  const commitLater = useDebouncedCallback(commit, DOUBLE_CLICK_WINDOW_MS);

  const change = (next: JobOutcome[]) => {
    const ordered = orderedOutcomes(next);
    const viaMouse = mouseActivation.current;
    mouseActivation.current = false;
    if (!viaMouse) {
      gesture.current = null;
      commitLater.cancel();
      commit(outcomes, ordered);
      return;
    }
    if (gesture.current) gesture.current.next ??= ordered;
    setPreview({ from: outcomes, next: ordered });
    commitLater(outcomes, ordered);
  };

  const selectOnly = (outcome: JobOutcome) => {
    const pressed = gesture.current;
    const stillCurrent = pressed?.outcome === outcome && (pressed.from === outcomes || (pressed.next !== undefined && sameOutcomes(pressed.next, checked)));
    const started = stillCurrent ? pressed.baseline : shown.filter((other) => offered.includes(other));
    const wasSole = started.length === 1 && started[0] === outcome;
    gesture.current = null;
    commitLater.cancel();
    commit(outcomes, wasSole ? offered.filter((other) => other !== outcome) : [outcome]);
  };

  const rememberGesture = (outcome: JobOutcome, event: MouseEvent) => {
    if (event.button !== 0 || event.detail > 1) return;
    gesture.current = { outcome, baseline: shown.filter((other) => offered.includes(other)), from: outcomes };
  };

  return (
    <div
      className={classes.chips}
      role="group"
      aria-label={t('fileList.thisRunGroup')}
      onPointerDownCapture={(event: PointerEvent) => { mouseActivation.current = event.pointerType === 'mouse'; }}
      onKeyDownCapture={() => { mouseActivation.current = false; }}
    >
      <Chip.Group multiple value={[...shown]} onChange={(next) => change(next as JobOutcome[])}>
        {offered.map((outcome) => (
          <Chip
            key={outcome}
            value={outcome}
            variant="light"
            color={OUTCOME_COLORS[outcome]}
            size="sm"
            wrapperProps={{
              onMouseDownCapture: (event: MouseEvent) => rememberGesture(outcome, event),
              onDoubleClick: () => selectOnly(outcome),
            }}
            classNames={{ label: chipClasses.label }}
            styles={{ label: { minHeight: TOUCH_TARGET, fontFamily: 'var(--mantine-font-family-monospace)' } }}
          >
            {outcomeLabel(t, job.kind, outcome)} {countFor(outcome)}
          </Chip>
        ))}
      </Chip.Group>
      <Button
        size="compact-sm"
        variant="default"
        style={{ minHeight: TOUCH_TARGET }}
        ff="monospace"
        aria-pressed={allOn}
        onClick={() => {
          gesture.current = null;
          commitLater.cancel();
          setPreview(null);
          onShowAll();
        }}
      >
        {total === undefined ? t('outcome.showAll') : t('outcome.all', { count: total, formatted: format.number(total) })}
      </Button>
      <NativeSelect
        size="xs"
        classNames={{ root: chipClasses.reason, input: chipClasses.reasonInput }}
        aria-label={t('outcome.byIssue', { defaultValue: 'Filter by issue' })}
        value={issue ?? ''}
        onChange={(event) => {
          gesture.current = null;
          commitLater.cancel();
          setPreview(null);
          mouseActivation.current = false;
          onIssue(ISSUE_OUTCOMES.find((outcome) => outcome === event.currentTarget.value) ?? null);
        }}
        data={[
          { value: '', label: t('outcome.byIssue', { defaultValue: 'Filter by issue' }) },
          ...ISSUE_OUTCOMES.map((outcome) => ({
            value: outcome,
            label: t('fileOrganization.reasonCount', { reason: outcomeLabel(t, job.kind, outcome), value: countFor(outcome) }),
          })),
        ]}
      />
      {reasons.length > 0 ? (
        <NativeSelect
          ref={reasonRef}
          size="xs"
          classNames={{ root: chipClasses.reason, input: chipClasses.reasonInput }}
          aria-label={t('outcome.byReason')}
          value={reason}
          onChange={(event) => onReason(event.currentTarget.value)}
          data={[
            { value: '', label: t('outcome.byReason') },
            ...reasons.map((code) => {
              const label = reasonLabel(t, code);
              const count = reasonCounts?.[code] ?? 0;
              return {
                value: code,
                label: count > 0 ? t('fileOrganization.reasonCount', { reason: label, value: format.number(count) }) : label,
              };
            }),
          ]}
        />
      ) : null}
      <Text size="xs" c="dimmed">{t('outcome.wholeJob')}</Text>
    </div>
  );
}
