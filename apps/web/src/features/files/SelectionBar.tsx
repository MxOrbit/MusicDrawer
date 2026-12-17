import { Anchor, Button, Menu, Text } from '@mantine/core';
import { IconDots, type Icon } from '@tabler/icons-react';
import { motion } from 'motion/react';
import { useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import { AnimatedNumber } from '../../app/AnimatedNumber';
import { MotionFade } from '../../app/MotionFade';
import { useReducedUiMotion } from '../../app/motion';
import classes from './SelectionBar.module.css';

export interface BarAction {
  id: string;
  label: string;
  icon: Icon;
  run: (trigger: HTMLElement) => void;
  disabled?: boolean;
  primary?: boolean;
  /** Shown after the "More" menu, as the last button. */
  last?: boolean;
  /** Kept in the bar ahead of the others while it fits. A pinned action that does not fit moves into the menu too. */
  pinned?: boolean;
  opensDialog?: boolean;
}

const BUTTON_GAP = 4;
/** Small buttons keep more actions in the bar on narrow screens. */
const BUTTON_SIZE = { size: 'sm' } as const;
/** The label before the real width of "More" has been measured. */
const MORE_FALLBACK_WIDTH = 96;

/**
 * Chooses which actions stay in the bar. Pinned actions come first, then the rest in order, and every
 * action that does not fit goes into the "More" menu with its label. When everything fits there is no menu.
 */
export function fitActions(
  actions: readonly Pick<BarAction, 'id' | 'pinned'>[],
  widths: readonly number[],
  moreWidth: number,
  available: number,
): ReadonlySet<string> {
  const total = widths.reduce((sum, width) => sum + width, 0) + BUTTON_GAP * Math.max(0, widths.length - 1);
  if (total <= available) {
    return new Set(actions.map((action) => action.id));
  }
  let used = moreWidth;
  const visible = new Set<string>();
  const byPriority = [
    ...actions.map((action, index) => ({ action, index })).filter(({ action }) => action.pinned),
    ...actions.map((action, index) => ({ action, index })).filter(({ action }) => !action.pinned),
  ];
  let othersFit = true;
  for (const { action, index } of byPriority) {
    const width = (widths[index] ?? 0) + BUTTON_GAP;
    if (!action.pinned && !othersFit) continue;
    if (used + width <= available) {
      used += width;
      visible.add(action.id);
    } else if (!action.pinned) {
      // The unpinned actions keep their order, so the first one that does not fit ends them.
      othersFit = false;
    }
  }
  return visible;
}

interface SelectionBarProps {
  count: number;
  hidden: number;
  unavailable: number;
  progress?: string;
  actions: readonly BarAction[];
  /** The job the user started last, shown for a few seconds with a link to it. */
  started: Job | null;
  onViewStarted: (job: Job) => void;
  onShowHidden: () => void;
  onRemoveUnavailable: () => void;
}

/** The actions for the selected files, as a pill over the list. Actions that do not fit move into "More". */
export function SelectionBar({ count, hidden, unavailable, progress, actions, started, onViewStarted, onShowHidden, onRemoveUnavailable }: SelectionBarProps) {
  const { t } = useTranslation();
  const reduced = useReducedUiMotion();
  const rowRef = useRef<HTMLDivElement>(null);
  const measureRef = useRef<HTMLDivElement>(null);
  const [visibleKey, setVisibleKey] = useState<string | null>(null);
  const moreLabel = t('selection.more');
  const layoutKey = actions.map((action) => `${action.id}:${action.label}`).join('|') + `|${moreLabel}`;

  useLayoutEffect(() => {
    const row = rowRef.current;
    const measure = measureRef.current;
    if (row === null || measure === null) return;
    const fit = () => {
      const buttons = [...measure.querySelectorAll<HTMLElement>('[data-measure]')];
      const widths = buttons.slice(0, actions.length).map((button) => button.getBoundingClientRect().width);
      const moreWidth = buttons[actions.length]?.getBoundingClientRect().width || MORE_FALLBACK_WIDTH;
      const visible = fitActions(actions, widths, moreWidth, row.getBoundingClientRect().width);
      setVisibleKey([...visible].join('|'));
    };
    fit();
    const observer = new ResizeObserver(fit);
    observer.observe(row);
    for (const button of measure.querySelectorAll('[data-measure]')) observer.observe(button);
    return () => observer.disconnect();
    // The measured buttons only change with the actions and their labels.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [layoutKey]);

  const visibleIds = visibleKey === null ? new Set(actions.map((action) => action.id)) : new Set(visibleKey.split('|'));
  const shown = actions.filter((action) => visibleIds.has(action.id) && !action.last);
  const shownLast = actions.filter((action) => visibleIds.has(action.id) && action.last);
  const overflow = actions.filter((action) => !visibleIds.has(action.id));

  return (
    <div className={classes.dock}>
      <motion.section className={classes.pill} role="region" aria-label={t('selection.barLabel')}
        initial={reduced ? false : { opacity: 0.55, y: 4 }} animate={{ opacity: 1, y: 0 }}>
        <Text className={classes.count} role="status" aria-live="polite">
          <AnimatedNumber value={count} format={(value) => t('selection.summary', { count: Math.round(value) })} />
        </Text>
        <div className={classes.notes}>
          {hidden > 0 ? (
            <Anchor component="button" type="button" size="sm" onClick={onShowHidden}>
              {t('selection.hidden', { count: hidden })}
            </Anchor>
          ) : null}
          {unavailable > 0 ? (
            <span className={classes.warning}>
              {t('selection.unavailable', { count: unavailable })}{' '}
              <Anchor component="button" type="button" size="sm" onClick={onRemoveUnavailable}>
                {t('selection.removeUnavailable')}
              </Anchor>
            </span>
          ) : null}
          {progress ? <Text ff="monospace" size="sm" c="dimmed">{progress}</Text> : null}
          {started ? (
            <MotionFade key={started.id}><Text size="sm" role="status">
              {t('selection.jobStarted', { kind: t(`jobKind.${started.kind}`) })}{' '}
              <Anchor component="button" type="button" size="sm" onClick={() => onViewStarted(started)}>{t('selection.viewJob')}</Anchor>
            </Text></MotionFade>
          ) : null}
        </div>
        <div className={classes.actions} ref={rowRef}>
          {shown.map((action) => <ActionButton key={action.id} action={action} />)}
          {overflow.length > 0 ? <MoreActions actions={overflow} label={moreLabel} /> : null}
          {shownLast.map((action) => <ActionButton key={action.id} action={action} />)}
        </div>
        <div className={classes.measure} ref={measureRef} aria-hidden>
          <div className={classes.measureRow}>
            {actions.map((action) => <ActionButton key={action.id} action={action} measuring />)}
            <Button data-measure tabIndex={-1} {...BUTTON_SIZE} variant="default" leftSection={<IconDots size={16} />}>{moreLabel}</Button>
          </div>
        </div>
      </motion.section>
    </div>
  );
}

function MoreActions({ actions, label }: { actions: readonly BarAction[]; label: string }) {
  const [opened, setOpened] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);

  useLayoutEffect(() => {
    if (!opened) return;
    // A fast Escape can arrive before Mantine moves focus into the opened menu.
    const close = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented) return;
      event.preventDefault();
      setOpened(false);
      trigger.current?.focus({ preventScroll: true });
    };
    window.addEventListener('keydown', close, true);
    return () => window.removeEventListener('keydown', close, true);
  }, [opened]);

  return (
    <Menu position="top-end" withinPortal opened={opened} onChange={setOpened} closeOnEscape={false}>
      <Menu.Target>
        <Button {...BUTTON_SIZE} ref={trigger} data-selection-action="more" variant="default"
          leftSection={<IconDots size={16} aria-hidden />}>{label}</Button>
      </Menu.Target>
      <Menu.Dropdown>
        {actions.map((action) => <MenuEntry key={action.id} action={action} />)}
      </Menu.Dropdown>
    </Menu>
  );
}

function buttonProps(action: BarAction) {
  return {
    variant: action.primary ? ('filled' as const) : action.id === 'clear' ? ('subtle' as const) : ('default' as const),
    color: action.id === 'clear' ? 'gray' : undefined,
  };
}

function ActionButton({ action, measuring = false }: { action: BarAction; measuring?: boolean }) {
  const icon = <action.icon size={16} aria-hidden />;
  if (measuring) {
    return (
      <Button data-measure tabIndex={-1} {...BUTTON_SIZE} {...buttonProps(action)} leftSection={icon}>
        {action.label}
      </Button>
    );
  }
  return (
    <Button {...BUTTON_SIZE} {...buttonProps(action)} data-selection-action={action.id} disabled={action.disabled}
      aria-haspopup={action.opensDialog ? 'dialog' : undefined} leftSection={icon} onClick={(event) => action.run(event.currentTarget)}>
      {action.label}
    </Button>
  );
}

function MenuEntry({ action }: { action: BarAction }) {
  return (
    <Menu.Item leftSection={<action.icon size={16} aria-hidden />} disabled={action.disabled}
      aria-haspopup={action.opensDialog ? 'dialog' : undefined} onClick={(event) => {
        const triggerId = event.currentTarget.closest('[role="menu"]')?.getAttribute('aria-labelledby');
        action.run((triggerId && document.getElementById(triggerId)) || event.currentTarget);
      }}>
      {action.label}
    </Menu.Item>
  );
}
