import { useVirtualizer } from '@tanstack/react-virtual';
import { useRef, type ReactNode } from 'react';
import classes from './VirtualList.module.css';

/** Rows render at this size until the scroll container reports its real size. */
const INITIAL_HEIGHT = 480;

interface VirtualListProps<T> {
  items: readonly T[];
  label: string;
  rowHeight: number;
  height: string;
  getKey: (item: T) => string;
  renderRow: (item: T, index: number) => ReactNode;
}

/** A scrollable list of equally tall rows that renders only the rows in view, so large selections stay fast. */
export function VirtualList<T>({ items, label, rowHeight, height, getKey, renderRow }: VirtualListProps<T>) {
  const scroller = useRef<HTMLDivElement>(null);
  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scroller.current,
    estimateSize: () => rowHeight,
    overscan: 6,
    initialRect: { width: 320, height: INITIAL_HEIGHT },
    getItemKey: (index) => getKey(items[index] as T),
  });

  return (
    <div ref={scroller} className={classes.scroller} style={{ height }}>
      <ul aria-label={label} className={classes.list} style={{ height: virtualizer.getTotalSize() }}>
        {virtualizer.getVirtualItems().map((row) => (
          <li
            key={row.key}
            className={classes.row}
            style={{ height: rowHeight, transform: `translateY(${row.start}px)` }}
            aria-setsize={items.length}
            aria-posinset={row.index + 1}
          >
            {renderRow(items[row.index] as T, row.index)}
          </li>
        ))}
      </ul>
    </div>
  );
}
