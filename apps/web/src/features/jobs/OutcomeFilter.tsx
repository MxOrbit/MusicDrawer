import { Button, Chip, NativeSelect, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useDebouncedCallback } from '@mantine/hooks';
import { useEffect, useRef, useState, type MouseEvent, type PointerEvent, type Ref } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { MISSING_TAGS } from '../../api/query';
import { isJobActive, type Job, type JobOutcome, type JobOutcomeCount, type ReasonCounts } from '../../api/types';
import { jobView, useViewState } from '../console/viewStore';
import { jobListQuery } from '../files/model';
import { useFormatters } from '../../i18n/format';
import { filterReasonsFor, reasonLabel } from './labels';
import { jobKeys } from './queries';
import {
  applicableOutcomes, orderedOutcomes, OUTCOME_COLORS, outcomeLabel, sameOutcomes, type OutcomeChoice,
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
  loadingReasons: boolean;
  reasonRef?: Ref<HTMLSelectElement>;
  hasBusyTimeouts?: boolean;
  onOutcomes: (outcomes: JobOutcome[]) => void;
  onPendingChange: (pending: boolean) => void;
  /** Shows every result type of the job, also types that appear later. The reason goes too, because it would still hide rows. */
  onShowAll: () => void;
  onReason: (reason: string) => void;
}

/** Which result types of a job the list shows. Every type is its own checkbox, so any mix can be chosen. */
export function OutcomeFilter({ job, outcomes, counts, reason, reasonCounts, loadingReasons, reasonRef, hasBusyTimeouts, onOutcomes, onPendingChange, onShowAll, onReason }: OutcomeFilterProps) {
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
  const [state, update] = useViewState(jobView(job.id));
  const restricted = checked.length < offered.length;
  const recorded = Object.entries(reasonCounts ?? {})
    // Tagging already has an outcome chip for results with no data.
    .filter(([code, count]) => code !== 'tag_no_data' && count > 0)
    .map(([code]) => code);
  const offeredReasons = job.kind === 'scan'
    ? hasBusyTimeouts ? ['file_busy_timeout'] : []
    : filterReasonsFor(job.kind);
  // A reason that occurs elsewhere in the run stays reachable even if the current filters give it zero matches.
  const reasons = loadingReasons ? [] : [...new Set([...offeredReasons, ...recorded, ...(reason ? [reason] : [])])]
    .filter((code) => reasonCounts === undefined || isJobActive(job) || code === reason || (reasonCounts[code] ?? 0) > 0);

  const hasFilters = state.search !== '' || state.conditions.length > 0 || !!state.missing;
  const excludesRows = counts?.some(({ outcome, count }) => count > 0 && !checked.includes(outcome)) ?? restricted;
  const scoped = excludesRows || hasFilters;
  const api = useApi();
  // Each reason is a possible replacement for the current one. Changing it reuses the same counts.
  const query = jobListQuery({ ...state, reason: '' }, job.kind);
  const filtered = useQuery({
    queryKey: [...jobKeys.reasonCounts(job.id), query],
    meta: { currentFiles: hasFilters },
    queryFn: ({ signal }) => api.getReasonCounts(job.id, signal, query),
    enabled: scoped && reasons.length > 0 && !pending && !isJobActive(job),
    retry: false,
  });
  const matches = pending ? undefined : scoped ? filtered.data : reasonCounts;
  const totalForReason = reasonCounts?.[reason] ?? 0;
  const conflict = reason && restricted && totalForReason > 0
    && matches !== undefined && (matches[reason] ?? 0) === 0;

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
              const count = matches?.[code] ?? 0;
              const value = matches && (count > 0 || reasonCounts?.[code]) ? format.number(count) : '';
              return {
                value: code,
                label: value ? t('fileOrganization.reasonCount', { reason: label, value }) : label,
              };
            }),
          ]}
        />
      ) : null}
      {job.kind === 'tag' && (
        <NativeSelect
          size="xs"
          classNames={{ root: chipClasses.reason, input: chipClasses.reasonInput }}
          aria-label={t('filters.currentMissing')}
          value={state.missing ?? ''}
          onChange={(event) => update({ missing: MISSING_TAGS.find((field) => field === event.currentTarget.value) })}
          data={[
            { value: '', label: state.missing ? t('filters.clearMissing') : t('filters.currentMissing') },
            ...MISSING_TAGS.map((field) => ({
              value: field,
              label: `${t('fileList.current')} · ${t(`filters.without.${field}`)}`,
            })),
          ]}
        />
      )}
      {conflict ? (
        <Button size="compact-sm" variant="light" onClick={() => update({ outcomes: 'all' })}>
          {hasFilters ? t('outcome.removeRestriction') : t('outcome.expandReason', { value: format.number(totalForReason) })}
        </Button>
      ) : null}
      {(scoped || reason) && <Text size="xs" c="dimmed">{t('outcome.wholeJob')}</Text>}
    </div>
  );
}
