import { Anchor, Button, Menu, Text } from '@mantine/core';
import { IconChevronDown, IconDots, type Icon } from '@tabler/icons-react';
import { Fragment, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import classes from './SelectionBar.module.css';

export interface BarAction {
  id: string;
  label: string;
  icon: Icon;
  run?: () => void;
  disabled?: boolean;
  primary?: boolean;
  /** Entries of an "Organize" style menu. */
  menu?: readonly BarAction[];
  /** Shown after the "More" menu, as the last button. */
  last?: boolean;
  /** Kept in the bar ahead of the others while it fits. A pinned action that does not fit moves into the menu too. */
  pinned?: boolean;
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
      <section className={classes.pill} role="region" aria-label={t('selection.barLabel')}>
        <Text className={classes.count} role="status" aria-live="polite">
          {t('selection.summary', { count })}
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
          {progress ? <Text size="sm" c="dimmed">{progress}</Text> : null}
          {started ? (
            <Text size="sm" role="status">
              {t('selection.jobStarted', { kind: t(`jobKind.${started.kind}`) })}{' '}
              <Anchor component="button" type="button" size="sm" onClick={() => onViewStarted(started)}>{t('selection.viewJob')}</Anchor>
            </Text>
          ) : null}
        </div>
        <div className={classes.actions} ref={rowRef}>
          {shown.map((action) => <ActionButton key={action.id} action={action} />)}
          {overflow.length > 0 ? (
            <Menu position="top-end" withinPortal>
              <Menu.Target>
                <Button {...BUTTON_SIZE} variant="default" leftSection={<IconDots size={16} aria-hidden />}>{moreLabel}</Button>
              </Menu.Target>
              <Menu.Dropdown>
                {overflow.map((action) => (
                  <Fragment key={action.id}>
                    {action.menu ? (
                      <>
                        <Menu.Label>{action.label}</Menu.Label>
                        {action.menu.map((entry) => <MenuEntry key={entry.id} action={entry} />)}
                      </>
                    ) : (
                      <MenuEntry action={action} />
                    )}
                  </Fragment>
                ))}
              </Menu.Dropdown>
            </Menu>
          ) : null}
          {shownLast.map((action) => <ActionButton key={action.id} action={action} />)}
        </div>
        <div className={classes.measure} ref={measureRef} aria-hidden>
          <div className={classes.measureRow}>
            {actions.map((action) => <ActionButton key={action.id} action={action} measuring />)}
            <Button data-measure tabIndex={-1} {...BUTTON_SIZE} variant="default" leftSection={<IconDots size={16} />}>{moreLabel}</Button>
          </div>
        </div>
      </section>
    </div>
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
      <Button data-measure tabIndex={-1} {...BUTTON_SIZE} {...buttonProps(action)} leftSection={icon} rightSection={action.menu ? <IconChevronDown size={14} /> : undefined}>
        {action.label}
      </Button>
    );
  }
  if (action.menu) {
    return (
      <Menu position="top-start" withinPortal>
        <Menu.Target>
          <Button {...BUTTON_SIZE} variant="default" disabled={action.disabled} leftSection={icon} rightSection={<IconChevronDown size={14} aria-hidden />}>
            {action.label}
          </Button>
        </Menu.Target>
        <Menu.Dropdown>
          {action.menu.map((entry) => <MenuEntry key={entry.id} action={entry} />)}
        </Menu.Dropdown>
      </Menu>
    );
  }
  return (
    <Button {...BUTTON_SIZE} {...buttonProps(action)} disabled={action.disabled} leftSection={icon} onClick={action.run}>
      {action.label}
    </Button>
  );
}

function MenuEntry({ action }: { action: BarAction }) {
  return (
    <Menu.Item leftSection={<action.icon size={16} aria-hidden />} disabled={action.disabled} onClick={action.run}>
      {action.label}
    </Menu.Item>
  );
}
