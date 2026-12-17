import { ActionIcon, Menu } from '@mantine/core';
import { IconChevronRight, IconDots, IconFolder } from '@tabler/icons-react';
import { useMutation, useQueries } from '@tanstack/react-query';
import { defaultRangeExtractor, useVirtualizer, type Range } from '@tanstack/react-virtual';
import { motion } from 'motion/react';
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type FocusEvent, type KeyboardEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { useApi } from '../../api/ApiProvider';
import { useReducedUiMotion } from '../../app/motion';
import { baseName } from '../library/paths';
import { useCreateJob } from '../jobs/queries';
import { useShell } from './ShellContext';
import classes from './Sidebar.module.css';

/** An explicit address of a folder. The root is `?dir=`, so it differs from a bare `/` that returns to the folder the user left. */
export const libraryHref = (directory: string) => `/?dir=${encodeURIComponent(directory)}`;

/** The height of a row. It matches the height of `.node` in the stylesheet. */
const ROW_HEIGHT = 28;
const OVERSCAN = 10;
/** Rows render at this size until the scroll container reports its real size. */
const INITIAL_RECT = { width: 240, height: 480 };

function isAncestor(candidate: string, directory: string): boolean {
  return candidate === '' || directory === candidate || directory.startsWith(`${candidate}/`);
}

/** The folders above a folder, from the root down. The root has none. */
function ancestorsOf(path: string): string[] {
  const names = path.split('/').filter((name) => name !== '');
  return names.map((_, index) => names.slice(0, index).join('/'));
}

interface TreeRow {
  path: string;
  label: string;
  depth: number;
  expanded: boolean;
  /** A folder is known to have no subfolders only after its listing came back empty. */
  leaf: boolean;
  posinset: number;
  setsize: number;
}

/** The folders the user opened or closed. A folder without an entry is open when it is the root or holds the anchor, which is the current folder or the last one while another page shows. */
type Toggles = ReadonlyMap<string, boolean>;

function isExpanded(path: string, toggles: Toggles, anchor: string): boolean {
  return toggles.get(path) ?? (path === '' || (path !== anchor && isAncestor(path, anchor)));
}

/** The folders whose listing the tree needs, which are the open folders that can be reached through open folders. */
function listedPaths(toggles: Toggles, anchor: string): string[] {
  const candidates = new Set<string>(['', ...ancestorsOf(anchor)]);
  for (const [path, open] of toggles) {
    if (open) candidates.add(path);
  }
  return [...candidates].filter((path) => [...ancestorsOf(path), path].every((folder) => isExpanded(folder, toggles, anchor)));
}

/** The subfolders of the folders whose listing arrived. A map keeps folders named like `constructor` or `__proto__` apart from inherited properties. */
type Listings = ReadonlyMap<string, readonly string[]>;

function flatten(listings: Listings, toggles: Toggles, anchor: string, rootLabel: string): TreeRow[] {
  const rows: TreeRow[] = [];
  const visit = (path: string, label: string, depth: number, posinset: number, setsize: number) => {
    const children = listings.get(path);
    const expanded = isExpanded(path, toggles, anchor);
    rows.push({ path, label, depth, expanded, leaf: children !== undefined && children.length === 0, posinset, setsize });
    if (expanded && children !== undefined) {
      children.forEach((child, index) => visit(child, baseName(child), depth + 1, index + 1, children.length));
    }
  };
  visit('', rootLabel, 0, 1, 1);
  return rows;
}

interface FolderRowProps extends TreeRow {
  /** The distance of the row from the top of the tree. */
  start: number;
  isCurrent: boolean;
  /** The one row of the tree that is in the Tab order. */
  active: boolean;
  entering: boolean;
  onToggle: (path: string, expanded: boolean) => void;
  onActivate: (path: string) => void;
  onNavigate: () => void;
  onScan: (path: string) => void;
  onRunJob: (path: string) => void;
  onCopy: (path: string) => void;
}

const FolderRow = memo(function FolderRow({
  path,
  label,
  depth,
  expanded,
  leaf,
  posinset,
  setsize,
  start,
  isCurrent,
  active,
  entering,
  onToggle,
  onActivate,
  onNavigate,
  onScan,
  onRunJob,
  onCopy,
}: FolderRowProps) {
  const { t } = useTranslation();
  const reduced = useReducedUiMotion();
  const tabIndex = active ? 0 : -1;

  return (
    <div
      role="treeitem"
      className={classes.treeRow}
      data-path={path}
      aria-level={depth + 1}
      aria-setsize={setsize}
      aria-posinset={posinset}
      aria-selected={isCurrent}
      aria-expanded={leaf ? undefined : expanded}
      style={{ height: ROW_HEIGHT, transform: `translateY(${start}px)` }}
    >
      <motion.div className={classes.node} data-current={isCurrent || undefined} style={{ paddingInlineStart: `${depth * 0.75}rem` }}
        initial={entering && !reduced ? { opacity: 0.55 } : false} animate={{ opacity: 1 }}>
        {leaf ? (
          <span className={classes.chevronSpace} aria-hidden />
        ) : (
          <button
            type="button"
            className={classes.chevron}
            tabIndex={-1}
            aria-label={expanded ? t('folders.collapse', { name: label }) : t('folders.expand', { name: label })}
            onClick={() => {
              onActivate(path);
              onToggle(path, !expanded);
            }}
          >
            <motion.span className={classes.chevronIcon} initial={false} animate={{ rotate: expanded ? 90 : 0 }} aria-hidden>
              <IconChevronRight size={12} />
            </motion.span>
          </button>
        )}
        <Link
          className={classes.nodeLink}
          to={libraryHref(path)}
          data-path={path}
          tabIndex={tabIndex}
          title={path === '' ? undefined : `/${path}`}
          aria-current={isCurrent ? 'page' : undefined}
          onClick={() => {
            onActivate(path);
            onNavigate();
          }}
        >
          <IconFolder size={14} aria-hidden style={{ verticalAlign: '-2px', marginInlineEnd: 4 }} />
          {label}
        </Link>
        <Menu position="bottom-end" withinPortal>
          <Menu.Target>
            <ActionIcon
              className={classes.nodeMenu}
              data-tree-menu
              tabIndex={tabIndex}
              variant="subtle"
              color="gray"
              size="sm"
              aria-label={t('folders.menu', { name: label })}
            >
              <IconDots size={14} aria-hidden />
            </ActionIcon>
          </Menu.Target>
          <Menu.Dropdown>
            <Menu.Item onClick={() => onScan(path)}>{t('folders.scan')}</Menu.Item>
            <Menu.Item onClick={() => onRunJob(path)}>{t('folders.runJob')}</Menu.Item>
            <Menu.Item onClick={() => onCopy(path)}>{t('folders.copyPath')}</Menu.Item>
          </Menu.Dropdown>
        </Menu>
      </motion.div>
    </div>
  );
});

/** The tree row that holds an event target, or null for a target outside the rows, such as an open menu in its portal. */
function rowOf(target: EventTarget): HTMLElement | null {
  return target instanceof Element ? target.closest<HTMLElement>('[role="treeitem"]') : null;
}

/**
 * The folders of the music library, loaded one level at a time. The current folder is null on a page that is not the
 * library. Then no folder is marked, and the tree keeps the last folder as the place that stays open and in view and
 * holds the Tab stop. The open folders are flattened into one list
 * and only the rows in view are rendered, so a folder with thousands of subfolders costs no more than a small one.
 */
export const FolderTree = memo(function FolderTree({ current, onNavigate }: { current: string | null; onNavigate: () => void }) {
  const { t } = useTranslation();
  const api = useApi();
  const { open: openPanel, jobStarted, announce } = useShell();
  const [toggles, setToggles] = useState<Toggles>(() => new Map());
  const [focusedPath, setFocusedPath] = useState<string | null>(null);
  const [anchor, setAnchor] = useState(current ?? '');
  const scrollRef = useRef<HTMLDivElement>(null);
  const treeRef = useRef<HTMLDivElement>(null);
  const pendingFocus = useRef<string | null>(null);
  const scrolledTo = useRef<string | null>(null);

  // Moving to another folder, for example from the file list, returns the Tab stop to that folder.
  if (current !== null && current !== anchor) {
    setAnchor(current);
    setFocusedPath(null);
  }

  const paths = useMemo(() => listedPaths(toggles, anchor), [toggles, anchor]);
  const collectListings = useCallback(
    (results: { data?: { directories: string[] } }[]): Listings =>
      new Map(results.flatMap((result, index) => (result.data === undefined ? [] : [[paths[index] as string, result.data.directories] as const]))),
    [paths],
  );
  const listings = useQueries({
    queries: paths.map((path) => ({
      queryKey: ['directories', path],
      queryFn: ({ signal }: { signal: AbortSignal }) => api.listDirectories(path, signal),
      retry: false,
      staleTime: 30_000,
    })),
    combine: collectListings,
  });

  const rootLabel = t('directoryPicker.root');
  const rows = useMemo(() => flatten(listings, toggles, anchor, rootLabel), [listings, toggles, anchor, rootLabel]);
  const indexByPath = useMemo(() => new Map(rows.map((row, index) => [row.path, index])), [rows]);
  const previousIndex = useRef(indexByPath);
  useLayoutEffect(() => { previousIndex.current = indexByPath; }, [indexByPath]);

  const currentIndex = current === null ? -1 : (indexByPath.get(current) ?? -1);
  const activePath = [focusedPath, anchor, ''].find((path) => path !== null && indexByPath.has(path)) as string;
  const activeIndex = indexByPath.get(activePath) as number;

  // The row with the Tab stop always renders, so scrolling the tree never drops the focus.
  const rangeExtractor = useCallback(
    (range: Range) => {
      const indexes = defaultRangeExtractor(range);
      return indexes.includes(activeIndex) ? indexes : [...indexes, activeIndex].sort((first, second) => first - second);
    },
    [activeIndex],
  );
  // A stable key function lets the virtualizer keep its measurements while only the scroll position changes.
  const getItemKey = useCallback((index: number) => (rows[index] as TreeRow).path, [rows]);
  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: OVERSCAN,
    initialRect: INITIAL_RECT,
    rangeExtractor,
    getItemKey,
  });

  // The current folder comes into view once per folder, so a deep link shows its folder and later scrolling by the user stays.
  useEffect(() => {
    if (currentIndex < 0 || scrolledTo.current === current) return;
    scrolledTo.current = current;
    virtualizer.scrollToIndex(currentIndex, { align: 'auto' });
  }, [current, currentIndex, virtualizer]);

  const focusPendingRow = useCallback(() => {
    const path = pendingFocus.current;
    if (path === null) return;
    const links = treeRef.current?.querySelectorAll<HTMLAnchorElement>('a[data-path]') ?? [];
    const link = [...links].find((candidate) => candidate.dataset.path === path);
    if (link === undefined) return;
    pendingFocus.current = null;
    link.focus({ preventScroll: true });
  }, []);
  // A row that was not rendered yet takes the focus after the render that adds it.
  useLayoutEffect(focusPendingRow);

  const toggle = useCallback((path: string, expanded: boolean) => setToggles((previous) => new Map(previous).set(path, expanded)), []);
  const activate = useCallback((path: string) => setFocusedPath(path), []);

  const moveTo = (index: number) => {
    const target = rows[index];
    if (target === undefined) return;
    pendingFocus.current = target.path;
    setFocusedPath(target.path);
    virtualizer.scrollToIndex(index, { align: 'auto' });
    focusPendingRow();
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const rowElement = rowOf(event.target);
    const onMenuButton = event.target instanceof Element && event.target.closest('[data-tree-menu]') !== null;
    if (rowElement === null || onMenuButton || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    const index = indexByPath.get(rowElement.dataset.path ?? '');
    const row = index === undefined ? undefined : rows[index];
    if (index === undefined || row === undefined) return;

    switch (event.key) {
      case 'ArrowDown':
        moveTo(index + 1);
        break;
      case 'ArrowUp':
        moveTo(index - 1);
        break;
      case 'Home':
        moveTo(0);
        break;
      case 'End':
        moveTo(rows.length - 1);
        break;
      case 'ArrowRight':
        if (row.leaf) break;
        if (!row.expanded) toggle(row.path, true);
        else if ((rows[index + 1]?.depth ?? 0) > row.depth) moveTo(index + 1);
        break;
      case 'ArrowLeft':
        if (row.expanded && !row.leaf) {
          toggle(row.path, false);
        } else {
          const parentIndex = rows.findLastIndex((candidate, position) => position < index && candidate.depth < row.depth);
          if (parentIndex >= 0) moveTo(parentIndex);
        }
        break;
      default:
        return;
    }
    event.preventDefault();
  };

  const handleFocus = (event: FocusEvent<HTMLDivElement>) => {
    const path = rowOf(event.target)?.dataset.path;
    if (path !== undefined) setFocusedPath(path);
  };

  const { mutate: startScan } = useCreateJob((job) => {
    announce(t('inspector.started', { kind: t('jobKind.scan') }));
    jobStarted(job);
  });
  const { mutate: copyPath } = useMutation({ mutationFn: (value: string) => navigator.clipboard.writeText(value) });
  const scan = useCallback((path: string) => startScan({ kind: 'scan', directory: path }), [startScan]);
  const runJob = useCallback((path: string) => openPanel({ mode: 'action', kind: 'tag', target: { kind: 'folder', directory: path } }), [openPanel]);
  const copy = useCallback((path: string) => copyPath(path === '' ? '/' : path), [copyPath]);

  return (
    <div ref={scrollRef} className={classes.scroll}>
      <div
        ref={treeRef}
        className={classes.tree}
        role="tree"
        aria-label={t('folders.label')}
        style={{ height: virtualizer.getTotalSize() }}
        onKeyDown={handleKeyDown}
        onFocus={handleFocus}
      >
        {virtualizer.getVirtualItems().map((item) => {
          const row = rows[item.index] as TreeRow;
          return (
            <FolderRow
              key={item.key}
              {...row}
              entering={previousIndex.current.size > 1 && !previousIndex.current.has(row.path)}
              start={item.start}
              isCurrent={current !== null && row.path === current}
              active={item.index === activeIndex}
              onToggle={toggle}
              onActivate={activate}
              onNavigate={onNavigate}
              onScan={scan}
              onRunJob={runJob}
              onCopy={copy}
            />
          );
        })}
      </div>
    </div>
  );
});
