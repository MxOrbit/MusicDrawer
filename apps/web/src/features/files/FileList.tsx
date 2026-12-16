import { Button, Checkbox } from '@mantine/core';
import { useWindowVirtualizer } from '@tanstack/react-virtual';
import { useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent, type RefObject } from 'react';
import { useTranslation } from 'react-i18next';
import type { JobKind } from '../../api/types';
import { FileRow } from './FileRow';
import rowClasses from './FileRow.module.css';
import classes from './FileList.module.css';
import type { ListRow } from './model';

const CONSOLE_ROW_HEIGHT = 52;
const JOB_ROW_HEIGHT = 84;
const PREFETCH_DISTANCE = 20;

/**
 * The sticky headers that span the list's width, such as the page header and the top bar of a narrow window.
 * A sticky sidebar or inspector beside the list does not cover its width, so it is left out.
 */
function coveringHeaders(frame: HTMLElement): HTMLElement[] {
  const frameBox = frame.getBoundingClientRect();
  const headers: HTMLElement[] = [];
  for (let node: HTMLElement | null = frame; node !== null; node = node.parentElement) {
    for (let sibling = node.previousElementSibling; sibling !== null; sibling = sibling.previousElementSibling) {
      if (!(sibling instanceof HTMLElement) || getComputedStyle(sibling).position !== 'sticky') continue;
      const box = sibling.getBoundingClientRect();
      if (box.left <= frameBox.left + 1 && box.right >= frameBox.right - 1) headers.push(sibling);
    }
  }
  return headers;
}

/** Where a sticky header ends once it is pinned, which does not depend on the current scroll position. */
function pinnedBottom(header: HTMLElement): number {
  const top = Number.parseFloat(getComputedStyle(header).top);
  return (Number.isFinite(top) ? top : 0) + header.getBoundingClientRect().height;
}

/** Pins the list header directly under the sticky page headers, however far they wrap. */
function useStickyTop(frameRef: RefObject<HTMLDivElement | null>) {
  useLayoutEffect(() => {
    const frame = frameRef.current;
    if (frame === null) return undefined;
    const observer = new ResizeObserver(update);
    let observed: HTMLElement[] = [];

    function update() {
      if (frame === null) return;
      const headers = coveringHeaders(frame);
      const top = Math.floor(Math.max(0, ...headers.map(pinnedBottom)));
      frame.style.setProperty('--file-list-sticky-top', `${top}px`);
      if (headers.length !== observed.length || headers.some((header, index) => header !== observed[index])) {
        observer.disconnect();
        observed = headers;
        for (const header of headers) observer.observe(header);
      }
    }

    update();
    window.addEventListener('resize', update);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', update);
    };
  }, [frameRef]);
}

export interface FileListProps {
  variant: 'console' | 'job';
  kind?: JobKind;
  rows: readonly ListRow[];
  selected: ReadonlySet<string>;
  matching: MatchingCheckbox;
  onToggleMatching: () => void;
  onToggle: (key: string, shiftKey: boolean) => void;
  /** Selects every selectable row between two rows, such as with Shift and the arrow keys. */
  onExtend: (fromKey: string, toKey: string) => void;
  /** The row the arrow keys moved to. The inspector follows it while it is open. */
  onActivate: (row: ListRow) => void;
  onView: (row: ListRow) => void;
  onCopyPath: (path: string) => void;
  /** True once the first page has loaded, which is when a saved scroll position can come back. */
  ready: boolean;
  hasNextPage: boolean;
  isFetchingNextPage: boolean;
  fetchNextPage: () => void;
  /** The rows shown are from the previous query while the new one loads. */
  stale?: boolean;
  scroll: { initial: number; onChange: (offset: number) => void; albumOrigin?: { trackId: string; top: number } | null };
}

export interface MatchingCheckbox {
  checked: boolean;
  indeterminate: boolean;
  disabled: boolean;
  label: string;
}

export function FileList({
  variant,
  kind,
  rows,
  selected,
  matching,
  onToggleMatching,
  onToggle,
  onExtend,
  onActivate,
  onView,
  onCopyPath,
  ready,
  hasNextPage,
  isFetchingNextPage,
  fetchNextPage,
  stale = false,
  scroll,
}: FileListProps) {
  const { t } = useTranslation();
  const selectMatchingId = useId();
  const listRef = useRef<HTMLDivElement>(null);
  const frameRef = useRef<HTMLDivElement>(null);
  useStickyTop(frameRef);
  const restored = useRef(false);

  const virtualizer = useWindowVirtualizer({
    count: rows.length,
    estimateSize: () => (variant === 'job' ? JOB_ROW_HEIGHT : CONSOLE_ROW_HEIGHT),
    overscan: 8,
    scrollMargin: listRef.current?.offsetTop ?? 0,
    getItemKey: (index) => rows[index]?.key ?? index,
  });
  const virtualRows = virtualizer.getVirtualItems();
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const pendingFocus = useRef<string | null>(null);
  const pendingAlbumOrigin = useRef(scroll.albumOrigin);
  const signatures = useRef(new Map<string, string>());
  const [flashing, setFlashing] = useState<ReadonlySet<string>>(new Set());
  const flashTimer = useRef(0);
  const anchor = useRef<{ key: string; offset: number; index: number } | null>(null);
  const lastVisibleIndex = virtualRows[virtualRows.length - 1]?.index ?? -1;

  useEffect(() => {
    if (hasNextPage && !isFetchingNextPage && lastVisibleIndex >= rows.length - PREFETCH_DISTANCE) {
      fetchNextPage();
    }
  }, [hasNextPage, isFetchingNextPage, fetchNextPage, lastVisibleIndex, rows.length]);

  useEffect(() => {
    if (restored.current || !ready) {
      return;
    }
    const top = (listRef.current?.getBoundingClientRect().top ?? 0) + window.scrollY;
    const reachable = top + virtualizer.getTotalSize() - window.innerHeight;
    if (scroll.initial <= reachable || !hasNextPage) {
      window.scrollTo(0, scroll.initial);
      restored.current = true;
    } else if (!isFetchingNextPage) {
      fetchNextPage();
    }
  }, [ready, rows.length, hasNextPage, isFetchingNextPage, fetchNextPage, scroll.initial, virtualizer]);

  useLayoutEffect(() => {
    const kept = anchor.current;
    if (kept === null || !restored.current) return;
    const index = rows.findIndex((row) => row.key === kept.key);
    if (index === -1 || index === kept.index) return;
    // Rows were added or removed above the viewport. Put the row the user was looking at back where it was.
    virtualizer.scrollToIndex(index, { align: 'start' });
    window.scrollBy(0, -kept.offset);
    anchor.current = { ...kept, index };
  }, [rows, virtualizer]);

  useLayoutEffect(() => {
    let frame = 0;
    const onScroll = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        if (!restored.current) return;
        scroll.onChange(window.scrollY);
        const first = virtualizer.getVirtualItems()[0];
        const row = first === undefined ? undefined : rows[first.index];
        anchor.current = first === undefined || row === undefined
          ? null
          : { key: row.key, index: first.index, offset: first.start - virtualizer.options.scrollMargin - (window.scrollY - (listRef.current?.offsetTop ?? 0)) };
      });
    };
    window.addEventListener('scroll', onScroll, { passive: true });
    return () => {
      cancelAnimationFrame(frame);
      window.removeEventListener('scroll', onScroll);
    };
  }, [scroll, virtualizer, rows]);

  useEffect(() => {
    const next = new Map<string, string>();
    const changed: string[] = [];
    for (const row of rows) {
      const signature = `${row.current?.revision ?? ''}|${row.current?.availability ?? ''}|${row.result?.status ?? ''}|${row.result?.reason ?? ''}|${row.result?.actual_path ?? ''}|${row.result?.updated_fields.join(',') ?? ''}`;
      const previous = signatures.current.get(row.key);
      if (previous !== undefined && previous !== signature) changed.push(row.key);
      next.set(row.key, signature);
    }
    signatures.current = next;
    if (changed.length > 0) {
      window.clearTimeout(flashTimer.current);
      setFlashing(new Set(changed));
      flashTimer.current = window.setTimeout(() => setFlashing(new Set()), 600);
    }
  }, [rows]);

  useEffect(() => () => window.clearTimeout(flashTimer.current), []);

  useEffect(() => {
    const key = pendingFocus.current;
    if (key === null) return;
    const element = listRef.current?.querySelector<HTMLElement>(`[data-row-key="${CSS.escape(key)}"]`);
    if (element) {
      element.focus({ preventScroll: true });
      pendingFocus.current = null;
    }
  });

  useEffect(() => {
    const origin = pendingAlbumOrigin.current;
    if (!origin || !restored.current || stale) return;
    if (document.activeElement !== document.body) {
      pendingAlbumOrigin.current = null;
      return;
    }
    const link = listRef.current?.querySelector<HTMLAnchorElement>(`[data-row-key="${CSS.escape(origin.trackId)}"] [data-library-album-link]`);
    if (link) {
      pendingAlbumOrigin.current = null;
      // Row measurements can differ after the virtual list remounts.
      window.scrollBy(0, link.getBoundingClientRect().top - origin.top);
      setActiveKey(origin.trackId);
      link.focus({ preventScroll: true });
    } else {
      const index = rows.findIndex((row) => row.key === origin.trackId);
      if (index !== -1) virtualizer.scrollToIndex(index, { align: 'center' });
    }
  });

  const firstKey = rows[0]?.key ?? null;
  const tabKey = activeKey !== null && rows.some((row) => row.key === activeKey) ? activeKey : firstKey;

  function moveTo(index: number, extend: boolean) {
    const target = rows[index];
    if (target === undefined) return;
    const from = rows.findIndex((row) => row.key === activeKey);
    setActiveKey(target.key);
    pendingFocus.current = target.key;
    virtualizer.scrollToIndex(index, { align: 'auto' });
    if (extend && from !== -1) {
      const fromRow = rows[from];
      if (fromRow !== undefined) onExtend(fromRow.key, target.key);
    }
    onActivate(target);
  }

  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    const target = event.target as HTMLElement;
    const rowElement = target.closest<HTMLElement>('[data-row-key]');
    const key = rowElement?.dataset.rowKey;
    if (key === undefined || event.metaKey || event.ctrlKey || event.altKey) return;
    // A button or checkbox inside a row keeps Space and Enter. The arrow keys move between rows from anywhere in a row.
    const onRow = target === rowElement;
    const index = rows.findIndex((row) => row.key === key);
    if (index === -1) return;
    const row = rows[index] as ListRow;
    switch (event.key) {
      case 'ArrowDown':
      case 'j':
        event.preventDefault();
        moveTo(Math.min(index + 1, rows.length - 1), event.shiftKey);
        break;
      case 'ArrowUp':
      case 'k':
        event.preventDefault();
        moveTo(Math.max(index - 1, 0), event.shiftKey);
        break;
      case 'Home':
        event.preventDefault();
        moveTo(0, false);
        break;
      case 'End':
        event.preventDefault();
        moveTo(rows.length - 1, false);
        break;
      case ' ':
      case 'x':
        if (!onRow) return;
        event.preventDefault();
        onToggle(row.key, false);
        break;
      case 'Enter':
      case 'o':
        if (!onRow) return;
        event.preventDefault();
        onView(row);
        break;
      default:
    }
  }

  return (
    <div ref={frameRef} data-stale={stale || undefined} className={classes.frame}>
      <div className={classes.sticky}>
        {variant === 'job' ? (
          <div className={rowClasses.row} data-variant="job" data-groups role="group" aria-label={t('fileList.groupsLabel')}>
            <span className={rowClasses.groupCurrent}>{t('fileList.currentFile')}</span>
            <span className={rowClasses.headerRun}>{t('fileList.thisRun')}</span>
          </div>
        ) : null}
        <div className={rowClasses.row} data-variant={variant} data-header>
          <Checkbox
            id={selectMatchingId}
            className={rowClasses.check}
            checked={matching.checked}
            indeterminate={matching.indeterminate}
            disabled={matching.disabled}
            onChange={onToggleMatching}
            aria-label={matching.label}
          />
          <label htmlFor={selectMatchingId} className={rowClasses.headerSelect}>{matching.label}</label>
          <span className={rowClasses.headerColumn}>{t('fileList.columnTitle')}</span>
          <span className={rowClasses.headerColumn}>{t('fileList.columnArtistAlbum')}</span>
          <span className={rowClasses.headerColumn} style={{ textAlign: 'end' }}>{t('fileList.columnNumber')}</span>
          <span className={rowClasses.headerColumn} />
          {variant === 'job' ? <span className={`${rowClasses.headerRun} ${rowClasses.headerColumn}`} aria-hidden /> : null}
        </div>
      </div>
      <div
        ref={listRef}
        role="list"
        aria-label={t('fileList.label')}
        className={classes.list}
        style={{ height: virtualizer.getTotalSize() }}
        onKeyDown={onKeyDown}
      >
        {virtualRows.map((virtualRow) => {
          const row = rows[virtualRow.index];
          if (row === undefined) {
            return null;
          }
          return (
            <div
              key={virtualRow.key}
              ref={virtualizer.measureElement}
              data-index={virtualRow.index}
              role="listitem"
              data-row-key={row.key}
              tabIndex={row.key === tabKey ? 0 : -1}
              onFocus={(event) => {
                if (event.target === event.currentTarget) setActiveKey(row.key);
              }}
              className={classes.virtual}
              style={{ transform: `translateY(${virtualRow.start - virtualizer.options.scrollMargin}px)` }}
            >
              <FileRow
                row={row}
                variant={variant}
                kind={kind}
                selected={selected.has(row.fileId ?? '') && row.fileId !== null}
                tabbable={row.key === tabKey}
                flash={flashing.has(row.key)}
                onToggle={onToggle}
                onView={onView}
                onCopyPath={onCopyPath}
              />
            </div>
          );
        })}
      </div>
      {hasNextPage ? (
        <div className={classes.more}>
          <Button variant="default" loading={isFetchingNextPage} onClick={fetchNextPage}>
            {isFetchingNextPage ? t('files.loadingMore') : t('files.loadMore')}
          </Button>
        </div>
      ) : null}
    </div>
  );
}
