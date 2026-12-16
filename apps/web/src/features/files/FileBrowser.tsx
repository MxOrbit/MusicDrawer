import { Alert, Button, Chip, Group, Loader, Text } from '@mantine/core';
import {
  IconArchive,
  IconClipboardCopy,
  IconCopy,
  IconDiscountCheck,
  IconEdit,
  IconTag,
  IconTrash,
  IconX,
} from '@tabler/icons-react';
import { useQueryClient } from '@tanstack/react-query';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation, useSearchParams } from 'react-router';
import { useApi } from '../../api/ApiProvider';
import type { ListQuery } from '../../api/query';
import type { FileJobKind, Job, JobKind } from '../../api/types';
import { useViewState, useViewStore } from '../console/viewStore';
import type { InspectorRequest, ActionTarget } from '../shell/inspectorRequest';
import { useShell } from '../shell/ShellContext';
import { useCopyPaths } from './copy';
import { FileList, type MatchingCheckbox } from './FileList';
import { FilterBar } from './FilterBar';
import classes from './FileBrowser.module.css';
import { isSelectable, isTombstone, jobListQuery, listQuery, type ListRow } from './model';
import { jobFileKeys, libraryKeys, useListRows, useSelectedRows, useSelectionReview, type FileSource } from './queries';
import { useSelection } from './selection';
import { SelectionBar, type BarAction } from './SelectionBar';
import type { ActionScope } from './ScopeSummary';

export interface FileBrowserProps {
  /** Key of the view store entry that keeps this list's filters, selection and scroll. */
  view: string;
  source: FileSource;
  /** Library only. The folder whose files the list shows. */
  directory?: string;
  /** The job whose results the list shows. Present for the job variant. */
  job?: Job;
  /** The outcome filter control of a job, placed next to the tag filters. */
  outcomeControl?: ReactNode;
  /** Shown when nothing matches because the list has no files at all. */
  emptyState: ReactNode;
  /** Shows the empty state even when a search or tag filter is active, because the outcome control hides every result. */
  emptyStateFirst?: boolean;
  /** Rendered between the filter bar and the list, such as the "Tag N files missing tags" shortcut of a job. */
  summary?: ReactNode;
  searchLabel: string;
  outcomePending?: boolean;
  /** Discard filter input drafts when a job shortcut opens an unfiltered view of a reason. */
  filterReset?: number;
}

/**
 * The list both the library and a job use. It owns paging, filtering and selecting. It never opens a
 * dialog. What the user wants to see or do goes to the inspector as a request.
 */
export function FileBrowser({ view, source, directory, job, outcomeControl, emptyState, emptyStateFirst = false, summary, searchLabel, outcomePending = false, filterReset }: FileBrowserProps) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const store = useViewStore();
  const [state, update] = useViewState(view);
  const selection = useSelection(view);
  const { open, close, request, lastStarted, previewLibraryDeletion } = useShell();
  const location = useLocation();
  const [params, setParams] = useSearchParams();
  const variant = source.kind === 'job' ? 'job' : 'console';

  const query: ListQuery = useMemo(
    () => (source.kind === 'job' ? jobListQuery(state) : listQuery(state, directory)),
    [source.kind, state, directory],
  );
  const listing = useListRows(source, query);
  const review = useSelectionReview(source, query, selection.ids);
  const selectedOnly = state.selectedOnly;
  const hasSelection = selection.ids.length > 0;
  const selectedRows = useSelectedRows(source, selection.ids, selectedOnly && hasSelection);
  const activeQuery = selectedOnly ? selectedRows : listing;
  const { rows, isError: failed, isPlaceholderData: stale } = activeQuery;
  const [selecting, setSelecting] = useState(false);
  const [searchPending, setSearchPending] = useState(false);
  const [confirmed, setConfirmed] = useState<{ selected: readonly string[]; scope: string; matches: readonly string[] } | null>(null);
  // One line of feedback for the latest action. A new action replaces what the previous one said.
  const [notice, setMessage] = useState<string | { scope: string; text: string }>('');
  const { copy, dialog: copyDialog } = useCopyPaths(setMessage);
  const controller = useRef<AbortController | null>(null);
  const lastToggled = useRef<string | null>(null);
  const jobKind: JobKind | null = job?.kind ?? null;

  const abortMatching = useCallback(() => {
    if (controller.current === null) return;
    controller.current.abort();
    controller.current = null;
    setSelecting(false);
  }, []);

  const scopeKey = JSON.stringify([view, source, query, selectedOnly]);
  const message = typeof notice === 'string' ? notice : notice.scope === scopeKey ? notice.text : '';
  useLayoutEffect(() => abortMatching, [scopeKey, selection.ids, outcomePending, searchPending, abortMatching]);

  useLayoutEffect(() => {
    if (request?.mode !== 'action' || request.target.kind !== 'files') return;
    const captured = request.target.selection;
    if (captured && (captured !== selection.ids || selecting)) close();
  }, [request, selection.ids, selecting, close]);

  useEffect(() => {
    if (confirmed && (confirmed.selected !== selection.ids || confirmed.scope !== scopeKey || review.current)) {
      setConfirmed(null);
    }
  }, [confirmed, selection.ids, scopeKey, review.current]);

  const matching = review.isPlaceholderData ? null : review.data?.matching ?? null;
  const hidden = review.data?.hidden ?? 0;
  const unavailableIds = review.data?.unavailable_ids ?? [];
  const unavailable = review.data?.unavailable ?? 0;
  const selectedMatching = review.data ? Math.max(0, review.data.total - review.data.hidden - review.data.unavailable) : 0;
  const confirmedMatches = confirmed?.selected === selection.ids && confirmed.scope === scopeKey && !review.current
    ? confirmed.matches
    : null;
  const allMatching = confirmedMatches !== null
    ? confirmedMatches.length > 0
    : review.current && matching !== null && matching > 0 && selectedMatching === matching;
  const filtersActive = state.search.trim() !== '' || state.conditions.length > 0;
  const mountedAt = useRef(location.key);
  const scroll = useMemo(() => ({
    initial: store.readScroll(view),
    onChange: (offset: number) => store.writeScroll(view, offset),
    albumOrigin: source.kind === 'library' ? store.readAlbumOrigin(mountedAt.current) : null,
  }), [store, view, source.kind]);

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: source.kind === 'library' ? libraryKeys.all : jobFileKeys.all(source.jobId) });
  };

  const openRow = (row: ListRow) => {
    setParams((previous) => {
      const next = new URLSearchParams(previous);
      next.set('file', row.key);
      return next;
    }, { replace: request?.mode === 'file' || request?.mode === 'record' });
    open(requestForRow(row, source, jobKind));
  };

  const fileParam = params.get('file');
  const fileLike = (candidate: InspectorRequest | null) => candidate?.mode === 'file' || candidate?.mode === 'record';

  // An address with `?file=` opens that row once its list has loaded, once for each value of the address.
  const reopened = useRef<string | null>(null);
  useEffect(() => {
    if (fileParam === null) {
      reopened.current = null;
      return;
    }
    if (request !== null || reopened.current === fileParam) return;
    const row = rows.find((candidate) => candidate.key === fileParam)
      ?? (source.kind === 'library' ? { key: fileParam, fileId: fileParam, current: null, result: null } : undefined);
    if (row !== undefined) {
      reopened.current = fileParam;
      open(requestForRow(row, source, jobKind));
    }
    // The panel is reopened by the address, so only the address and the loaded rows matter.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [fileParam, rows.length]);

  // The browser's Back button removes `?file=`, which closes the panel the address had opened.
  const hadFileParam = useRef(false);
  useEffect(() => {
    if (hadFileParam.current && fileParam === null && fileLike(request)) {
      close();
    }
    hadFileParam.current = fileParam !== null;
  }, [fileParam, request, close]);

  // Closing the panel, or replacing it with something else, takes `?file=` out of the address. An
  // address that has not opened its panel yet is left alone.
  const hadFilePanel = useRef(false);
  useEffect(() => {
    const showing = fileLike(request);
    if (hadFilePanel.current && !showing && fileParam !== null) {
      setParams((previous) => {
        const next = new URLSearchParams(previous);
        next.delete('file');
        return next;
      }, { replace: true });
    }
    hadFilePanel.current = showing;
    // Only a change of the panel matters here.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [request]);

  function toggle(key: string, shiftKey: boolean) {
    const row = rows.find((candidate) => candidate.key === key);
    if (row === undefined || row.fileId === null || !isSelectable(row)) return;
    setMessage('');
    const anchor = shiftKey ? rows.findIndex((candidate) => candidate.key === lastToggled.current) : -1;
    lastToggled.current = key;
    if (anchor !== -1) {
      const index = rows.indexOf(row);
      const [from, to] = anchor < index ? [anchor, index] : [index, anchor];
      selection.add(rows.slice(from, to + 1).filter(isSelectable).map((candidate) => candidate.fileId as string));
    } else {
      selection.toggle(row.fileId);
    }
  }

  function extend(fromKey: string, toKey: string) {
    const from = rows.findIndex((candidate) => candidate.key === fromKey);
    const to = rows.findIndex((candidate) => candidate.key === toKey);
    if (from === -1 || to === -1) return;
    setMessage('');
    const [start, end] = from < to ? [from, to] : [to, from];
    selection.add(rows.slice(start, end + 1).filter(isSelectable).map((candidate) => candidate.fileId as string));
  }

  // While the inspector shows a file, moving through the list moves the inspector with it.
  function follow(row: ListRow) {
    if (request?.mode === 'file' || request?.mode === 'record') {
      setParams((previous) => {
        const next = new URLSearchParams(previous);
        next.set('file', row.key);
        return next;
      }, { replace: true });
      open(requestForRow(row, source, jobKind));
    }
  }

  async function toggleMatching() {
    if (selectedOnly && hasSelection) {
      clearSelection();
      return;
    }
    if (controller.current !== null) return;
    if (allMatching) {
      // Before the debounced review arrives, the select-all response is the
      // exact set to remove. A later filter may have a different set of matches.
      const count = confirmedMatches?.length ?? selectedMatching;
      if (count === selection.ids.length) {
        selection.clear();
      } else if (confirmedMatches !== null) {
        selection.remove(confirmedMatches);
      } else {
        const keep = new Set([...(review.data?.hidden_ids ?? []), ...unavailableIds]);
        selection.replace(selection.ids.filter((id) => keep.has(id)));
      }
      const selected = store.read(view).selected;
      review.rememberDeselection(selected, count);
      setConfirmed({ selected, scope: scopeKey, matches: [] });
      setMessage({ scope: scopeKey, text: t('selection.deselected', { count }) });
      return;
    }
    const own = new AbortController();
    const before = store.read(view).selected;
    controller.current = own;
    setSelecting(true);
    setMessage('');
    try {
      const snapshot = source.kind === 'library'
        ? await api.selectLibraryFiles(query, undefined, own.signal)
        : await api.selectJobFiles(source.jobId, query, undefined, own.signal);
      if (own.signal.aborted || store.read(view).selected !== before || snapshot.ids.length === 0) return;
      selection.add(snapshot.ids);
      setMessage({ scope: scopeKey, text: t('selection.selected', { count: snapshot.ids.length }) });
      setConfirmed({ selected: store.read(view).selected, scope: scopeKey, matches: snapshot.ids });
    } catch {
      if (!own.signal.aborted) setMessage(t('selection.failed'));
    } finally {
      if (controller.current === own) {
        controller.current = null;
        setSelecting(false);
      }
    }
  }

  function clearSelection() {
    selection.clear();
    setMessage('');
  }

  /** The IDs and counts frozen for the panel that opens now. Unavailable files are left out. */
  function actionScope(snapshot = review.data): ActionScope {
    const gone = new Set(snapshot?.unavailable_ids);
    return {
      ids: selection.ids.filter((id) => !gone.has(id)),
      hidden: snapshot?.hidden ?? 0,
      unavailable: snapshot?.unavailable ?? 0,
    };
  }

  const openAction = (kind: FileJobKind, scope = actionScope()) => {
    const target: ActionTarget = { kind: 'files', scope, selection: selection.ids };
    open({ mode: 'action', kind, target });
  };

  async function findSelectedDuplicates() {
    if (source.kind !== 'job' || jobKind !== 'archive_music') {
      openAction('find_duplicates');
      return;
    }
    const own = new AbortController();
    const selected = selection.ids;
    controller.current = own;
    setSelecting(true);
    setMessage('');
    try {
      const snapshot = await api.selectJobFiles(source.jobId, query, selected, own.signal);
      if (own.signal.aborted || store.read(view).selected !== selected) return;
      if (snapshot.review === null) throw new Error('Missing selection review');
      openAction('find_duplicates', actionScope(snapshot.review));
    } catch {
      if (!own.signal.aborted) setMessage(t('selection.failed'));
    } finally {
      if (controller.current === own) {
        controller.current = null;
        setSelecting(false);
      }
    }
  }

  async function copySelectedPaths() {
    if (selection.ids.length === 0) return;
    setMessage('');
    const gone = new Set(unavailableIds);
    try {
      const records = await api.lookupFiles(selection.ids.filter((id) => !gone.has(id)));
      await copy(records.map((record) => record.path).sort((left, right) => left.localeCompare(right)));
    } catch {
      setMessage(t('selection.failed'));
    }
  }

  const files = selection.ids.length;
  const busy = selecting;
  const editorScope = { hidden, unavailable };
  const actions: BarAction[] = [
    {
      id: 'edit',
      label: files === 1 ? t('selection.editTags') : t('selection.editTagsMany'),
      icon: IconEdit,
      primary: true,
      pinned: true,
      disabled: busy,
      run: () => {
        const id = selection.ids[0];
        if (files === 1 && id !== undefined) open({ mode: 'file', fileId: id, rowKey: id });
        else open({ mode: 'editor', request: { mode: 'bulk', fileIds: selection.ids }, scope: editorScope });
      },
    },
    { id: 'release', label: t('selection.matchRelease'), icon: IconDiscountCheck, disabled: busy, run: () => open({ mode: 'editor', request: { mode: 'release', fileIds: selection.ids }, scope: editorScope }) },
    { id: 'tag', label: t('selection.tagFromSources'), icon: IconTag, disabled: busy, run: () => openAction('tag') },
    { id: 'archive', label: t('musicArchive.title'), icon: IconArchive, disabled: busy, run: () => openAction('archive_music') },
    { id: 'duplicates', label: t('selection.findDuplicates'), icon: IconCopy, disabled: busy, run: () => void findSelectedDuplicates() },
    { id: 'copy', label: t('selection.copyPaths'), icon: IconClipboardCopy, disabled: busy, run: () => void copySelectedPaths() },
    ...(source.kind === 'library' ? [{
      id: 'delete', label: t('libraryDeletion.preview'), icon: IconTrash, disabled: busy, opensDialog: true,
      run: (trigger: HTMLElement) => previewLibraryDeletion({ kind: 'tracks', ids: [...selection.ids] }, trigger),
    }] : []),
    { id: 'clear', label: t('selection.clear'), icon: IconX, pinned: true, last: true, run: clearSelection },
  ];

  const initialLoad = activeQuery.isPending && (!selectedOnly || hasSelection);
  const emptyList = rows.length === 0 && !initialLoad && !failed && !stale;
  const selectedView = selectedOnly && hasSelection;
  const matchingCheckbox: MatchingCheckbox = selectedView
    ? { checked: true, indeterminate: false, disabled: false, label: t('selection.clear') }
    : {
        checked: allMatching,
        indeterminate: confirmedMatches === null && !allMatching && hasSelection && (!review.current || selectedMatching > 0),
        label: t('fileList.selectMatching'),
        disabled: selecting
          || searchPending
          || outcomePending
          || stale
          || (review.current && matching === 0),
      };
  const active = job !== undefined && (job.status === 'queued' || job.status === 'running' || job.status === 'waiting_for_writes');

  return (
    <section className={classes.panel} aria-label={t('fileList.label')}>
      <div className={classes.toolbar}>
        <FilterBar
          key={filterReset}
          search={state.search}
          onSearch={(search) => update({ search })}
          conditions={state.conditions}
          onConditions={(conditions) => update({ conditions })}
          conditionSource={variant === 'job' ? t('fileList.current') : undefined}
          trailing={outcomeControl}
          searchLabel={searchLabel}
          onClear={() => update({ search: '', conditions: [], selectedOnly: false })}
          onSearchPending={setSearchPending}
          saveSearchOnLeave={source.kind === 'library'}
          extraChips={files > 0 ? (
            <Chip checked={selectedOnly} onChange={(checked) => update({ selectedOnly: checked })} size="xs" variant="light">
              {t('filters.selectedOnly')}
            </Chip>
          ) : null}
        />
      </div>
      <div className={classes.body}>
        {summary}
        <div className={classes.loadLine}>
          {selecting ? (
            <>
              <Loader size="xs" />
              <Text size="sm" role="status">{t('selection.loadingMatching')}</Text>
              <Button size="compact-sm" variant="subtle" onClick={abortMatching}>{t('selection.cancel')}</Button>
            </>
          ) : (
            <>
              <Text size="sm" c="dimmed" role="status">
                {initialLoad ? t('files.loadingMore') : matching === null ? '' : t(variant === 'job' ? 'fileList.selectableMatching' : 'fileList.matching', { count: matching })}
              </Text>
              {message ? <Text size="sm" c="dimmed" role="status" aria-live="polite">{message}</Text> : null}
            </>
          )}
          {active ? <Text size="sm" c="dimmed">{t('fileList.updatingLive')}</Text> : null}
        </div>

        {failed ? (
          <Alert color="red" role="alert">
            <Group justify="space-between">
              <Text size="sm">{t('files.loadFailed')}</Text>
              <Button size="compact-sm" variant="default" onClick={refresh}>{t('files.retry')}</Button>
            </Group>
          </Alert>
        ) : null}

        {emptyList ? (
          selectedOnly || (filtersActive && !emptyStateFirst) ? (
            <div className={classes.empty}>
              <Text fw={500}>{selectedOnly ? t('fileList.noSelected') : t('fileList.noMatches')}</Text>
              <div className={classes.emptyActions}>
                <Button variant="default" onClick={() => update({ search: '', conditions: [], selectedOnly: false })}>{t('filters.clear')}</Button>
              </div>
            </div>
          ) : (
            emptyState
          )
        ) : (
          <FileList
            variant={variant}
            kind={job?.kind}
            rows={rows}
            selected={selection.selected}
            matching={matchingCheckbox}
            onToggleMatching={() => void toggleMatching()}
            onToggle={toggle}
            onExtend={extend}
            onActivate={follow}
            onView={openRow}
            onCopyPath={(path) => {
              setMessage('');
              void copy([path]);
            }}
            ready={!initialLoad}
            stale={stale}
            hasNextPage={selectedOnly ? false : (listing.hasNextPage ?? false)}
            isFetchingNextPage={listing.isFetchingNextPage}
            fetchNextPage={() => void listing.fetchNextPage()}
            scroll={scroll}
          />
        )}
      </div>

      {files > 0 ? (
        <SelectionBar
          count={files}
          hidden={hidden}
          unavailable={unavailable}
          actions={actions}
          started={lastStarted}
          onViewStarted={(started) => open({ mode: 'job', jobId: started.id })}
          onShowHidden={() => update({ selectedOnly: true })}
          onRemoveUnavailable={() => selection.remove(unavailableIds)}
        />
      ) : null}
      {copyDialog}
    </section>
  );
}

function requestForRow(row: ListRow, source: FileSource, jobKind: JobKind | null): InspectorRequest {
  if (source.kind === 'job' && (isTombstone(row) || row.fileId === null)) {
    return { mode: 'record', rowKey: row.key, jobId: source.jobId, row, jobKind: jobKind ?? undefined };
  }
  return {
    mode: 'file',
    fileId: row.fileId ?? row.key,
    rowKey: row.key,
    row,
    jobKind: jobKind ?? undefined,
    ...(source.kind === 'job' ? { jobId: source.jobId } : {}),
  };
}
