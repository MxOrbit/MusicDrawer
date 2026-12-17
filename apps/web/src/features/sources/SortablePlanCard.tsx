import { ActionIcon, Group, Stack, UnstyledButton } from '@mantine/core';
import { IconArrowDown, IconArrowUp, IconChevronDown, IconGripVertical, IconTrash } from '@tabler/icons-react';
import { useIsPresent } from 'motion/react';
import { useLayoutEffect, useRef, type DragEvent, type ReactNode, type Ref } from 'react';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { MotionListItem } from '../../app/MotionListItem';
import classes from './SourcesPanel.module.css';

interface Props {
  ref?: Ref<HTMLLIElement>;
  id: string;
  index: number;
  total: number;
  layoutDependency: string;
  labels: { title: string; drag: string; up: string; down: string; remove: string };
  detailsId: string;
  expanded: boolean;
  focused?: boolean;
  focusKey?: string;
  dragId: string | null;
  summary: ReactNode;
  children: ReactNode;
  onDrag: (id: string | null) => void;
  onToggle: () => void;
  onRemove: () => void;
  onMove: (id: string, to: number) => void;
}

export function SortablePlanCard({ ref, id, index, total, layoutDependency, labels, detailsId, expanded, focused, focusKey, dragId, summary,
  children, onDrag, onToggle, onRemove, onMove }: Props) {
  const present = useIsPresent();
  const header = useRef<HTMLButtonElement>(null);
  const moveUp = useRef<HTMLButtonElement>(null);
  const moveDown = useRef<HTMLButtonElement>(null);
  const moveDirection = useRef<'up' | 'down' | null>(null);

  useLayoutEffect(() => {
    if (focusKey === undefined) return;
    header.current?.focus();
    header.current?.scrollIntoView?.({ block: 'center' });
  }, [focusKey]);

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
    <MotionListItem ref={ref} layoutDependency={layoutDependency}
      className={classes.step} data-dragging={dragId === id || undefined} data-focused={focused || undefined}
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
          role="img" aria-label={labels.drag}><IconGripVertical size={18} aria-hidden /></span>
        <UnstyledButton className={classes.stepToggle} ref={header} onClick={onToggle} aria-expanded={expanded}
          aria-controls={detailsId} data-autofocus={focused || undefined}>
          <span>{labels.title}</span>
          <IconChevronDown size={16} aria-hidden />
        </UnstyledButton>
        <Group gap={2} className={classes.stepActions}>
          <ActionIcon ref={moveUp} variant="subtle" color="gray" aria-label={labels.up}
            disabled={index === 0} onClick={() => move('up')}><IconArrowUp size={16} /></ActionIcon>
          <ActionIcon ref={moveDown} variant="subtle" color="gray" aria-label={labels.down}
            disabled={index === total - 1} onClick={() => move('down')}><IconArrowDown size={16} /></ActionIcon>
          <ActionIcon variant="subtle" color="red" aria-label={labels.remove} onClick={onRemove}><IconTrash size={16} /></ActionIcon>
        </Group>
      </div>
      <Stack gap="xs" className={classes.stepSummary}>{summary}</Stack>
      {/* Only the summary and inert row controls are retained during a list exit. */}
      {present ? (
        <MotionDisclosure id={detailsId} open={expanded}>
          <Stack className={classes.stepFields} gap="sm">{children}</Stack>
        </MotionDisclosure>
      ) : null}
    </MotionListItem>
  );
}
