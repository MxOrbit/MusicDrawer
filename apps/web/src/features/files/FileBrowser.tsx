import { Alert, Button, Chip, Group, Loader, Text } from '@mantine/core';
import {
  IconArchive,
  IconClipboardCopy,
  IconCopy,
  IconDiscountCheck,
  IconEdit,
  IconRefresh,
  IconTag,
  IconTrash,
  IconX,
} from '@tabler/icons-react';
import { useQueryClient } from '@tanstack/react-query';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation, useSearchParams } from 'react-router';
import { useApi } from '../../api/ApiProvider';
import type { SelectionResult } from '../../api/client';
import type { ListQuery, MissingTag } from '../../api/query';
import { ApiError } from '../../api/errors';
import { isJobActive, processedCount, type FileJobKind, type Job, type JobKind } from '../../api/types';
import { MotionFade } from '../../app/MotionFade';
import { useViewState, useViewStore } from '../console/viewStore';
import { selectedTagFieldLabel } from '../jobs/labels';
import { useJob } from '../jobs/queries';
import type { InspectorRequest, ActionTarget } from '../shell/inspectorRequest';
import { useShell } from '../shell/ShellContext';
import { useCopyPaths } from './copy';
import { DiagnosticExport } from './DiagnosticExport';
import { FileList, type MatchingCheckbox } from './FileList';
import { FilterBar } from './FilterBar';
import { FillResultNotice } from './FillResultNotice';
import { MissingTagFilters } from './MissingTagFilters';
import classes from './FileBrowser.module.css';
import { isSelectable, isTombstone, jobListQuery, jobRow, listQuery, rowPath, type ListRow } from './model';
import { jobFileKeys, refreshCurrentFiles, useListRows, useSelectedRows, useSelectionReview, type FileSource } from './queries';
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
    () => (source.kind === 'job' ? jobListQuery(state, job?.kind) : listQuery(state, directory)),
    [source.kind, state, directory, job?.kind],
  );
  const listing = useListRows(source, query);
  const review = useSelectionReview(source, query, selection.ids);
  const hasSelection = selection.ids.length > 0;
  const selectedOnly = state.selectedOnly && hasSelection;
  const selectedRows = useSelectedRows(source, selection.ids, selectedOnly);
  const activeQuery = selectedOnly ? selectedRows : listing;
  const { rows, isError: failed, isPlaceholderData: stale } = activeQuery;
  const [selecting, setSelecting] = useState<'matching' | 'retry' | null>(null);
  const [searchPending, setSearchPending] = useState(false);
  useLayoutEffect(() => {
    if (selectedOnly) setSearchPending(false);
  }, [selectedOnly]);
  const [confirmed, setConfirmed] = useState<{ selected: readonly string[]; scope: string; matches: readonly string[] } | null>(null);
  // One line of feedback for the latest action. A new action replaces what the previous one said.
  const [notice, setMessage] = useState<string | { scope: string; text: string }>('');
  const { copy, dialog: copyDialog } = useCopyPaths(setMessage);
  const controller = useRef<AbortController | null>(null);
  const latestRequest = useRef(request);
  const lastToggled = useRef<string | null>(null);
  const jobKind: JobKind | null = job?.kind ?? null;

  const abortMatching = useCallback(() => {
    if (controller.current === null) return;
    controller.current.abort();
    controller.current = null;
    setSelecting(null);
  }, []);

  const scopeKey = JSON.stringify([view, source, query, selectedOnly]);
  const [lastFill, setLastFill] = useState<{ scope: string; jobId: string }>();
  const fillJob = useJob(lastFill?.scope === scopeKey ? lastFill.jobId : '').data;
  const message = typeof notice === 'string' ? notice : notice.scope === scopeKey ? notice.text : '';
  useLayoutEffect(() => abortMatching, [scopeKey, selection.ids, outcomePending, searchPending, abortMatching]);
  useLayoutEffect(() => () => controller.current?.abort(), []);
  useLayoutEffect(() => {
    latestRequest.current = request;
  }, [request]);

  const selectionOutsideFilter = review.current && !!(review.data?.hidden || review.data?.unavailable);
  useLayoutEffect(() => {
    if (request?.mode !== 'action' || request.target.kind !== 'files') return;
    const captured = request.target.selection;
    const fill = request.target.fill;
    if ((captured && (captured !== selection.ids || selecting === 'matching'))
      || (fill && (fill.scopeKey !== scopeKey || searchPending))) {
      close();
    } else if (fill && selectionOutsideFilter) {
      close();
      fill.onChanged();
    }
  }, [request, selection.ids, selecting, scopeKey, searchPending, selectionOutsideFilter, close]);

  useEffect(() => {
    if (confirmed && (confirmed.selected !== selection.ids || confirmed.scope !== scopeKey || review.current)) {
      setConfirmed(null);
    }
  }, [confirmed, selection.ids, scopeKey, review.current]);

  const matching = review.matching;
  const hidden = selectedOnly || !review.current ? 0 : review.data?.hidden ?? 0;
  const unavailableIds = review.data?.unavailable_ids ?? [];
  const unavailable = review.data?.unavailable ?? 0;
  const selectedMatching = review.data ? Math.max(0, review.data.total - review.data.hidden - review.data.unavailable) : 0;
  const confirmedMatches = confirmed?.selected === selection.ids && confirmed.scope === scopeKey && !review.current
    ? confirmed.matches
    : null;
  const allMatching = confirmedMatches !== null
    ? confirmedMatches.length > 0
    : review.current && matching !== null && matching > 0 && selectedMatching === matching;
  const filtersActive = state.search.trim() !== '' || state.conditions.length > 0 || !!state.missing;
  const clearFilters = () => update({ search: '', conditions: [], missing: undefined, selectedOnly: false });
  const mountedAt = useRef(location.key);
  const scroll = useMemo(() => ({
    initial: store.readScroll(view),
    onChange: (offset: number) => store.writeScroll(view, offset),
    albumOrigin: source.kind === 'library' ? store.readAlbumOrigin(mountedAt.current) : null,
  }), [store, view, source.kind]);

  const refresh = () => {
    if (source.kind === 'library') void refreshCurrentFiles(queryClient);
    else void queryClient.invalidateQueries({ queryKey: jobFileKeys.all(source.jobId) });
  };

  const openRow = (row: ListRow, editField?: MissingTag) => {
    setParams((previous) => {
      const next = new URLSearchParams(previous);
      next.set('file', row.key);
      return next;
    }, { replace: request?.mode === 'file' || request?.mode === 'record' });
    open(requestForRow(row, source, jobKind, editField));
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

  function toggleMatching() {
    if (selectedOnly) {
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
    void loadMatches(({ ids }) => {
      if (ids.length === 0) return;
      selection.add(ids);
      setConfirmed({ selected: store.read(view).selected, scope: scopeKey, matches: ids });
    });
  }

  async function loadMatches(onReady: (snapshot: SelectionResult) => void, checked?: readonly string[]) {
    if (controller.current !== null) return;
    const own = new AbortController();
    const before = store.read(view).selected;
    controller.current = own;
    setSelecting('matching');
    setMessage('');
    try {
      const snapshot = source.kind === 'library'
        ? await api.selectLibraryFiles(query, checked, own.signal)
        : await api.selectJobFiles(source.jobId, query, checked, own.signal);
      if (!own.signal.aborted && store.read(view).selected === before) onReady(snapshot);
    } catch {
      if (!own.signal.aborted) setMessage(t('selection.failed'));
    } finally {
      if (controller.current === own) {
        controller.current = null;
        setSelecting(null);
      }
    }
  }

  function fillMissing(trigger: HTMLElement) {
    const field = query.missing;
    const maxRevision = review.counts?.max_revision;
    if (!field || maxRevision == null || source.kind !== 'library' || searchPending || stale || selecting) return;
    const onChanged = () => {
      setMessage({ scope: scopeKey, text: t('tagging.matchesChanged') });
      refresh();
    };
    const checked = hasSelection ? selection.ids : undefined;
    void loadMatches((snapshot) => {
      if (latestRequest.current !== request) return;
      // The inventory and its complete ID snapshot share path order. A same-size swap can
      // otherwise replace a visible file while the user is opening the confirmation.
      const changed = checked
        ? snapshot.review?.total !== checked.length || snapshot.review.hidden || snapshot.review.unavailable
        : snapshot.ids.length !== matching || rows.some((row, index) => row.fileId !== snapshot.ids[index]);
      if (changed) return onChanged();
      const ids = checked ? [...checked] : snapshot.ids;
      open({
        mode: 'action', kind: 'tag',
        target: {
          kind: 'files', selection: selection.ids, scope: { ids, hidden: 0, unavailable: 0 },
          fill: {
            field, directory: directory ?? '', scopeKey, maxRevision, onChanged,
            onStarted: (job) => setLastFill({ scope: scopeKey, jobId: job.id }),
          },
        },
      }, trigger);
    }, checked);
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
    setSelecting('matching');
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
        setSelecting(null);
      }
    }
  }

  const retryKind = source.kind === 'job' && job && !isJobActive(job)
    && (job.kind === 'tag' || job.kind === 'archive_music' || job.kind === 'find_duplicates') ? job.kind : null;
  const containsNonRetryable = rows.some((row) => row.fileId !== null && selection.selected.has(row.fileId)
    && row.result !== null && (row.result.outcome !== 'failed' && row.result.outcome !== 'blocked'));

  async function retrySelection(trigger: HTMLElement) {
    if (source.kind !== 'job' || retryKind === null || controller.current !== null) return;
    const selected = store.read(view).selected;
    if (selected.length === 0 || containsNonRetryable) return;
    const ids = [...selected];
    const own = new AbortController();
    const stillCurrent = () => !own.signal.aborted && store.read(view).selected === selected && latestRequest.current === request;
    controller.current = own;
    setSelecting('retry');
    setMessage('');
    try {
      const validated = await api.validateRetrySelection(source.jobId, ids, own.signal);
      if (!stillCurrent()) return;
      if (validated.ids.length !== ids.length || ids.some((id, index) => validated.ids[index] !== id)) {
        throw new ApiError(409, 'selection_changed', 'Retry scope changed');
      }
      const byId = new Map<string, string>();
      for (const file of await api.lookupJobFiles(source.jobId, ids, own.signal)) {
        const row = jobRow(file);
        if (row.fileId !== null && isSelectable(row) && row.current?.id === row.fileId
          && (row.result?.outcome === 'failed' || row.result?.outcome === 'blocked')) {
          byId.set(row.fileId, rowPath(row));
        }
      }
      if (!stillCurrent()) return;
      const files = ids.flatMap((id) => {
        const path = byId.get(id);
        return path === undefined ? [] : [{ id, path }];
      });
      if (files.length !== ids.length) throw new ApiError(409, 'selection_changed', 'Retry scope changed');
      open({ mode: 'action', kind: retryKind, target: { kind: 'retry_items', jobId: source.jobId, files } }, trigger);
    } catch (error) {
      if (!stillCurrent()) return;
      const message = error instanceof ApiError && error.status === 409
        ? t('selection.retryChanged', { defaultValue: 'The retry scope changed. Review the selected files and try again.' })
        : error instanceof ApiError && error.code === 'invalid_selection'
          ? t('selection.retryInvalid', { defaultValue: 'Select failed files and include the failed causes of any blocked files.' })
          : t('selection.retryFailed', { defaultValue: 'Could not validate the selected files.' });
      setMessage({ scope: scopeKey, text: message });
    } finally {
      if (controller.current === own) {
        controller.current = null;
        setSelecting(null);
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
  const busy = selecting !== null;
  const editorScope = { hidden, unavailable };
  const actions: BarAction[] = [
    ...(retryKind !== null && !containsNonRetryable ? [{
      id: 'retry',
      label: t('selection.retrySelected', { value: files }),
      icon: IconRefresh,
      pinned: true,
      disabled: busy || searchPending || outcomePending || stale,
      run: (trigger: HTMLElement) => void retrySelection(trigger),
    }] : []),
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
  ];

  const initialLoad = activeQuery.isPending;
  const emptyList = rows.length === 0 && !initialLoad && !failed && !stale;
  const matchingCheckbox: MatchingCheckbox = selectedOnly
    ? { checked: true, indeterminate: false, disabled: false, label: t('selection.clear') }
    : {
        checked: allMatching,
        indeterminate: confirmedMatches === null && !allMatching && hasSelection && (!review.current || selectedMatching > 0),
        label: t('fileList.selectMatching'),
        disabled: busy
          || searchPending
          || outcomePending
          || stale
          || matching === 0,
      };
  const active = job !== undefined && isJobActive(job);
  const showMissingFilters = source.kind === 'library' && !selectedOnly && (!!state.missing || (review.counts?.total ?? 0) > 0);
  const showMatchCount = !showMissingFilters || !!state.missing;
  const fillField = showMissingFilters && review.counts?.max_revision != null && matching && !failed && !emptyList
    && (!hasSelection || (review.current && !selectionOutsideFilter)) ? state.missing : undefined;
  const hasTagResults = job?.kind === 'tag' && !active && processedCount(job) > 0
    && !state.search && !state.reason && !state.conditions.length && (state.outcomes === null || state.outcomes === 'all');
  const noMissingInLibrary = state.missing && review.counts && review.counts.total > 0 && review.counts[state.missing] === 0;
  const emptyField = hasTagResults || noMissingInLibrary ? state.missing : undefined;

  const backLabel = t('selection.backToMatches', {
    search: state.search || t('fileList.label'),
    value: matching ?? '…',
  });
  const statusLine = showMatchCount || hasSelection || selecting || message ? (
    <div className={classes.loadLine}>
      {selecting ? (
        <>
          <MotionFade><Loader size="xs" /></MotionFade>
          <Text size="sm" role="status">{selecting === 'retry'
            ? t('selection.validatingRetry', { defaultValue: 'Checking the selected files…' })
            : t('selection.loadingMatching')}</Text>
          <Button size="compact-sm" variant="subtle" onClick={abortMatching}>{t('selection.cancel')}</Button>
        </>
      ) : showMatchCount ? (
        <Text size="sm" c="dimmed" role="status">
          {initialLoad ? t('files.loadingMore') : selectedOnly ? null : matching === null ? '' : t(variant === 'job' ? 'fileList.selectableMatching' : 'fileList.matching', { count: matching })}
        </Text>
      ) : null}
      {fillField && !(fillJob && isJobActive(fillJob)) && (
        <Button size="compact-sm" variant="light" leftSection={<IconTag size={15} aria-hidden />}
          classNames={{ root: classes.fill, label: classes.fillLabel }}
          disabled={busy || searchPending || initialLoad || stale}
          onClick={(event) => fillMissing(event.currentTarget)}>
          {t('tagging.fillOnly', { field: selectedTagFieldLabel(t, fillField) })}
          {hasSelection && ` · ${t('selection.summary', { count: files })}`}
        </Button>
      )}
      {files > 0 ? (
        <Button size="compact-sm" variant="subtle" color="gray" leftSection={<IconX size={14} aria-hidden />} onClick={clearSelection}>
          {t('selection.clear')}
        </Button>
      ) : null}
      {!selecting && message ? <MotionFade><Text size="sm" c="dimmed" role="status" aria-live="polite">{message}</Text></MotionFade> : null}
      {active ? <Text size="sm" c="dimmed">{t('fileList.updatingLive')}</Text> : null}
    </div>
  ) : null;

  if (source.kind === 'library' && emptyList && !filtersActive && !hasSelection && !searchPending) {
    return (
      <section className={classes.panel} aria-label={t('fileList.label')}>
        {emptyState && <MotionFade>{emptyState}</MotionFade>}
      </section>
    );
  }

  return (
    <section className={classes.panel} aria-label={t('fileList.label')}>
      <div className={classes.toolbar}>
        {selectedOnly ? (
          <Group gap="xs">
            <Chip checked onChange={() => update({ selectedOnly: false })} size="xs" variant="light">
              {t('filters.selectedOnly')}
            </Chip>
            <Button className={classes.back} variant="subtle" size="compact-sm" onClick={() => update({ selectedOnly: false })}>
              <span className={classes.backLabel}>{backLabel}</span>
            </Button>
          </Group>
        ) : (
          <FilterBar
            key={filterReset}
            search={state.search}
            onSearch={(search) => update({ search })}
            conditions={state.conditions}
            onConditions={(conditions) => update({ conditions })}
            conditionSource={variant === 'job' ? t('fileList.current') : undefined}
            trailing={outcomeControl}
            searchLabel={searchLabel}
            onClear={clearFilters}
            onSearchPending={setSearchPending}
            saveSearchOnLeave={source.kind === 'library'}
            extraChips={files > 0 ? (
              <Chip checked={false} onChange={() => update({ selectedOnly: true })} size="xs" variant="light">
                {t('filters.selectedOnly')}
              </Chip>
            ) : null}
          />
        )}
        {showMissingFilters && (
          <MissingTagFilters counts={review.counts} value={state.missing} onChange={(missing) => update({ missing })} />
        )}
        {fillJob && <FillResultNotice job={fillJob} onDismiss={() => setLastFill(undefined)} />}
      </div>
      <div className={classes.body}>
        {source.kind === 'job' || (!selectedOnly && summary) ? (
          <Group gap="xs">
            {selectedOnly ? null : summary}
            {source.kind === 'job' ? (
              <DiagnosticExport
                key={source.jobId}
                jobId={source.jobId}
                query={query}
                selectedIds={selectedOnly ? selection.ids : undefined}
                disabled={searchPending || outcomePending}
              />
            ) : null}
          </Group>
        ) : null}
        {emptyList ? statusLine : null}
        {failed ? (
          <MotionFade><Alert color="red" role="alert">
            <Group justify="space-between">
              <Text size="sm">{t('files.loadFailed')}</Text>
              <Button size="compact-sm" variant="default" onClick={refresh}>{t('files.retry')}</Button>
            </Group>
          </Alert></MotionFade>
        ) : null}

        {emptyList ? (
          selectedOnly || (filtersActive && !emptyStateFirst) ? (
            <MotionFade className={classes.empty}>
              <Text fw={500} role="status">
                {selectedOnly ? t('fileList.noSelected') : emptyField
                  ? t('filters.noMissing', { field: selectedTagFieldLabel(t, emptyField) })
                  : t('fileList.noMatches')}
              </Text>
              <div className={classes.emptyActions}>
                {selectedOnly ? (
                  <Button variant="default" onClick={() => update({ selectedOnly: false })}>{backLabel}</Button>
                ) : state.missing && (source.kind === 'job' || review.counts?.total) ? (
                  <Button variant="default" onClick={() => update({ missing: undefined })}>{t('filters.clearMissing')}</Button>
                ) : (
                  <Button variant="default" onClick={clearFilters}>{t('filters.clear')}</Button>
                )}
              </div>
            </MotionFade>
          ) : (
            emptyState ? <MotionFade>{emptyState}</MotionFade> : null
          )
        ) : (
          <FileList
            statusLine={statusLine}
            variant={variant}
            kind={job?.kind}
            missing={selectedOnly || stale ? undefined : query.missing}
            rows={rows}
            selected={selection.selected}
            matching={matchingCheckbox}
            onToggleMatching={toggleMatching}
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

function requestForRow(row: ListRow, source: FileSource, jobKind: JobKind | null, editField?: MissingTag): InspectorRequest {
  if (source.kind === 'job' && (isTombstone(row) || row.fileId === null)) {
    return { mode: 'record', rowKey: row.key, jobId: source.jobId, row, jobKind: jobKind ?? undefined };
  }
  return {
    mode: 'file',
    editField,
    fileId: row.fileId ?? row.key,
    rowKey: row.key,
    row,
    jobKind: jobKind ?? undefined,
    ...(source.kind === 'job' ? { jobId: source.jobId } : {}),
  };
}
