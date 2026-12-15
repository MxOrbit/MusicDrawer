import { Alert, Button, Group, Loader, NativeSelect, Pagination, Text, TextInput } from '@mantine/core';
import { useDebouncedValue } from '@mantine/hooks';
import { IconSearch } from '@tabler/icons-react';
import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query';
import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { CleanupCandidate, CleanupEntry, CleanupFilters, CleanupStatus, CleanupSummary } from '../../api/cleanup';
import { ApiError } from '../../api/errors';
import { isJobActive, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { jobView, useViewState, useViewStore } from '../console/viewStore';
import { useCopyPaths } from '../files/copy';
import { errorLabel } from '../jobs/labels';
import { CleanupPreviewDialog, type PreviewTarget } from './CleanupPreviewDialog';
import { CleanupRow } from './CleanupRow';
import { CLEANUP_CATEGORIES, CLEANUP_STATUSES } from './options';
import { containsMember, EMPTY_CLEANUP_VIEW, type CleanupView } from './view';
import classes from './Cleanup.module.css';

const PAGE_SIZE = 100;
const MEMBER_PAGE_SIZE = 50;

function CleanupSummaryBar({ summary, status, onStatus }: {
  summary: CleanupSummary;
  status: CleanupStatus | null;
  onStatus: (status: CleanupStatus | null) => void;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  const counts: Record<CleanupStatus, number> = {
    pending: summary.pending,
    needs_confirmation: summary.needs_confirmation,
    scan_issue: summary.scan_issues,
  };
  return (
    <div className={classes.summary} aria-label={t('cleanup.scanSummary')} role="group">
      {CLEANUP_STATUSES.map((entry) => (
        <Button key={entry} size="compact-sm" variant={status === entry ? 'light' : 'default'}
          aria-pressed={status === entry} onClick={() => onStatus(status === entry ? null : entry)}>
          {t(`cleanup.status.${entry}`)} · {format.number(counts[entry])}
        </Button>
      ))}
      <Text size="sm">{t('cleanup.knownSize', { size: format.fileSize(summary.bytes) })}</Text>
      {summary.unknown_bytes > 0 ? <Text size="sm" c="dimmed">{t('cleanup.unknownCount', { number: summary.unknown_bytes })}</Text> : null}
    </div>
  );
}

function PageControls({ page, total, pageSize, label, onChange }: {
  page: number;
  total: number;
  pageSize: number;
  label: string;
  onChange: (page: number) => void;
}) {
  const { t } = useTranslation();
  const start = (page - 1) * pageSize + 1;
  return (
    <Group gap="xs" justify="space-between">
      <Text size="sm" c="dimmed" aria-live="polite">{total > 0
        ? t('cleanup.range', { start, end: Math.min(start + pageSize - 1, total), total })
        : t('cleanup.matchCount', { total })}</Text>
      {total > pageSize ? (
        <Pagination
          size="xs"
          gap={4}
          total={Math.ceil(total / pageSize)}
          value={page}
          onChange={onChange}
          siblings={0}
          role="navigation"
          aria-label={label}
          getControlProps={(control) => ({ 'aria-label': t(`cleanup.pagination.${control}`) })}
          getItemProps={(pageNumber) => ({ 'aria-label': t('cleanup.pageNumber', { number: pageNumber }) })}
        />
      ) : null}
    </Group>
  );
}

function QueryError({ error, retry }: { error: Error; retry: () => void }) {
  const { t } = useTranslation();
  return <Alert color="red" role="alert">
    <Group gap="xs" justify="space-between">
      <Text size="sm">{error instanceof ApiError ? errorLabel(t, error) : t('detail.loadFailed')}</Text>
      <Button size="compact-sm" variant="default" onClick={retry}>{t('detail.retry')}</Button>
    </Group>
  </Alert>;
}

/** Paged, read-only scan results. Candidate selection uses the same filters as the list. */
export function CleanupResults({ job }: { job: Job }) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const view = jobView(job.id);
  const store = useViewStore();
  const [state, update] = useViewState(view);
  const cleanup = state.cleanup ?? EMPTY_CLEANUP_VIEW;
  const [search] = useDebouncedValue(state.search.trim(), 250);
  const searchPending = state.search.trim() !== search;
  const filters: CleanupFilters = { search: search || undefined, category: cleanup.category ?? undefined, status: cleanup.status ?? undefined };
  const { page, expanded, members } = cleanup;
  const active = isJobActive(job);
  const key = ['cleanup', job.id] as const;
  const results = useQuery({
    queryKey: [...key, 'candidates', filters, page],
    queryFn: ({ signal }) => api.listCleanupCandidates(job.id, { ...filters, offset: (page - 1) * PAGE_SIZE, limit: PAGE_SIZE }, signal),
    placeholderData: keepPreviousData,
    retry: false,
  });
  const data = results.data;
  const loadingResults = searchPending || results.isPending || results.isPlaceholderData;
  const rows = loadingResults ? [] : data?.items ?? [];
  const expandedId = rows.find((row) => row.id === expanded?.id)?.id ?? '';
  const memberPage = expanded?.page ?? 1;
  const memberResults = useQuery({
    queryKey: [...key, 'members', expandedId, memberPage],
    queryFn: ({ signal }) => api.listCleanupMembers(job.id, expandedId, { offset: (memberPage - 1) * MEMBER_PAGE_SIZE, limit: MEMBER_PAGE_SIZE }, signal),
    enabled: expandedId !== '',
    placeholderData: (previous, query) => query?.queryKey[3] === expandedId ? previous : undefined,
    retry: false,
  });
  const memberListId = useId();
  const selected = new Set(state.selected);
  const selectedInDirectory = members.filter(({ candidate }) => candidate === expandedId);
  const selectedMemberIds = new Set(selectedInDirectory.map(({ id }) => id));
  const memberParents = new Set(members.map(({ candidate }) => candidate));
  const count = selected.size + members.length;
  const [target, setTarget] = useState<PreviewTarget | null>(null);
  const [notice, setNotice] = useState('');
  const [selectionError, setSelectionError] = useState('');
  const [selecting, setSelecting] = useState(false);
  const selectionRequest = useRef<AbortController | null>(null);
  const { copy, dialog: copyDialog } = useCopyPaths(setNotice);
  const ready = !loadingResults && data !== undefined && (!expandedId || memberResults.isSuccess || memberResults.isError);

  const revision = useRef(job.revision);
  useEffect(() => {
    if (revision.current !== job.revision) {
      revision.current = job.revision;
      void queryClient.invalidateQueries({ queryKey: ['cleanup', job.id] });
    }
  }, [job.id, job.revision, queryClient]);

  useEffect(() => () => selectionRequest.current?.abort(), []);

  const restored = useRef(false);
  useLayoutEffect(() => {
    if (ready && !restored.current) {
      window.scrollTo(0, store.readScroll(view));
      restored.current = true;
    }
  }, [ready, store, view]);
  useEffect(() => {
    function saveScroll() {
      if (restored.current) store.writeScroll(view, window.scrollY);
    }
    window.addEventListener('scroll', saveScroll, { passive: true });
    return () => window.removeEventListener('scroll', saveScroll);
  }, [store, view]);

  function stopSelectionRequest() {
    if (selectionRequest.current) {
      selectionRequest.current.abort();
      selectionRequest.current = null;
      setSelecting(false);
    }
    setNotice('');
    setSelectionError('');
  }

  function updateCleanup(patch: Partial<CleanupView>) {
    update({ cleanup: { ...(store.read(view).cleanup ?? EMPTY_CLEANUP_VIEW), ...patch } });
  }

  function changeFilters(patch: Pick<Partial<CleanupView>, 'category' | 'status'>) {
    stopSelectionRequest();
    updateCleanup({ ...patch, page: 1, expanded: null });
  }

  useEffect(() => {
    const last = data && Math.max(1, Math.ceil(data.total / PAGE_SIZE));
    if (!loadingResults && last !== undefined && page > last) {
      const current = store.read(view).cleanup ?? EMPTY_CLEANUP_VIEW;
      update({ cleanup: { ...current, page: last, expanded: null } });
    }
  }, [data, loadingResults, page, store, update, view]);

  function selectCandidates(ids: readonly string[]) {
    const current = store.read(view);
    const options = current.cleanup ?? EMPTY_CLEANUP_VIEW;
    const added = new Set(ids);
    update({
      selected: [...new Set([...current.selected, ...added])],
      cleanup: { ...options, members: options.members.filter(({ candidate }) => !added.has(candidate)) },
    });
  }

  async function selectMatching() {
    if (selectionRequest.current || searchPending || filters.status === 'scan_issue') return;
    const request = new AbortController();
    selectionRequest.current = request;
    setSelecting(true);
    setNotice('');
    setSelectionError('');
    try {
      const { ids } = await api.selectCleanupCandidates(job.id, filters, request.signal);
      if (request.signal.aborted) return;
      selectCandidates(ids);
      if (ids.length === 0) setNotice(t('cleanup.noneSelectable'));
    } catch (error) {
      if (!request.signal.aborted) setSelectionError(error instanceof ApiError ? errorLabel(t, error) : t('cleanup.selectionFailed'));
    } finally {
      if (selectionRequest.current === request) {
        selectionRequest.current = null;
        setSelecting(false);
      }
    }
  }

  function toggleCandidate(candidate: CleanupCandidate, checked: boolean) {
    stopSelectionRequest();
    if (checked) selectCandidates([candidate.id]);
    else update({ selected: store.read(view).selected.filter((id) => id !== candidate.id) });
  }

  function toggleMember(candidate: CleanupCandidate, entry: CleanupEntry, checked: boolean) {
    stopSelectionRequest();
    const current = store.read(view);
    if (current.selected.includes(candidate.id)) return;
    const currentMembers = (current.cleanup ?? EMPTY_CLEANUP_VIEW).members;
    if (currentMembers.some((member) => member.candidate === candidate.id && containsMember(member, entry.path))) return;
    const selectedMembers = currentMembers.filter((member) =>
      member.candidate !== candidate.id || (member.id !== entry.id && (!checked || !containsMember(entry, member.path))),
    );
    if (checked) selectedMembers.push({ candidate: candidate.id, id: entry.id, path: entry.path, kind: entry.kind });
    updateCleanup({ members: selectedMembers });
  }

  const visiblePaths = rows.filter(({ id, selectable }) => selectable && selected.has(id)).map(({ path }) => path);
  const memberRows = memberResults.isPlaceholderData ? [] : memberResults.data?.items ?? [];
  for (const entry of memberRows) {
    if (selectedMemberIds.has(entry.id)) visiblePaths.push(entry.path);
  }

  return (
    <section aria-label={t('cleanup.results')} className={classes.results}>
      {data ? <CleanupSummaryBar summary={data.summary} status={cleanup.status} onStatus={(status) => changeFilters({ status })} /> : null}
      <div className={classes.filters} role="group" aria-label={t('cleanup.filters')}>
        <TextInput type="search" size="sm" label={t('cleanup.search')} leftSection={<IconSearch size={16} aria-hidden />}
          value={state.search} onChange={(event) => {
            stopSelectionRequest();
            update({ search: event.currentTarget.value, cleanup: { ...cleanup, page: 1, expanded: null } });
          }} />
        <NativeSelect size="sm" label={t('cleanup.filterCategory')} value={cleanup.category ?? ''}
          data={[{ value: '', label: t('cleanup.allCategories') }, ...CLEANUP_CATEGORIES.map((value) => ({ value, label: t(`cleanup.category.${value}`) }))]}
          onChange={(event) => changeFilters({ category: CLEANUP_CATEGORIES.find((value) => value === event.currentTarget.value) ?? null })} />
        <NativeSelect size="sm" label={t('cleanup.filterStatus')} value={cleanup.status ?? ''}
          data={[{ value: '', label: t('cleanup.allStatuses') }, ...CLEANUP_STATUSES.map((value) => ({ value, label: t(`cleanup.status.${value}`) }))]}
          onChange={(event) => changeFilters({ status: CLEANUP_STATUSES.find((value) => value === event.currentTarget.value) ?? null })} />
      </div>

      <div className={classes.selection}>
        <Group gap="xs">
          <Button size="compact-sm" variant="light" loading={selecting}
            disabled={loadingResults || results.isError || !data?.total || cleanup.status === 'scan_issue'}
            onClick={() => void selectMatching()}>{t('cleanup.selectMatching')}</Button>
          {count > 0 ? (
            <>
              <Button size="compact-sm" variant="default" disabled={visiblePaths.length === 0} onClick={() => void copy(visiblePaths)}>
                {t(visiblePaths.length === count ? 'selection.copyPaths' : 'cleanup.copyVisible')}
              </Button>
              <Button size="compact-sm" variant="subtle" onClick={() => {
                stopSelectionRequest();
                update({ selected: [], cleanup: { ...cleanup, members: [] } });
              }}>{t('selection.clear')}</Button>
            </>
          ) : null}
          <Text size="sm" role="status">{count > 0 ? t('cleanup.selectedCount', { number: count }) : ''}</Text>
        </Group>
        {data && data.summary.needs_confirmation > 0 && cleanup.status === null ? (
          <Text size="xs" c="dimmed">{t('cleanup.confirmationSelection')}</Text>
        ) : null}
        {notice ? <Text size="sm" role="status">{notice}</Text> : null}
        {selectionError ? <Text size="sm" c="red" role="alert">{selectionError}</Text> : null}
      </div>

      {results.isError ? <QueryError error={results.error} retry={() => void results.refetch()} /> : null}
      {data ? <PageControls page={page} total={data.total} pageSize={PAGE_SIZE} label={t('cleanup.resultPages')} onChange={(next) => updateCleanup({ page: next, expanded: null })} /> : null}
      {loadingResults ? <Group justify="center" p="md" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group> : null}
      {!loadingResults && data && rows.length === 0 ? (
        <Text className={classes.empty} size="sm" role="status">{t(active ? 'fileList.resultsAppear' : filters.search || filters.category || filters.status ? 'fileList.noMatches' : 'cleanup.noResults')}</Text>
      ) : null}
      {rows.length > 0 ? (
        <ul className={classes.list}>
          {rows.map((row) => {
            const checked = selected.has(row.id);
            const isExpanded = expandedId === row.id;
            return (
              <li key={row.id}>
                <CleanupRow entry={row} candidate={row}
                  selection={!row.selectable ? undefined : {
                    checked,
                    indeterminate: !checked && memberParents.has(row.id),
                    onChange: (next) => toggleCandidate(row, next),
                  }}
                  expansion={row.member_count > 0 ? {
                    open: isExpanded,
                    controls: isExpanded ? memberListId : undefined,
                    onChange: () => updateCleanup({ expanded: isExpanded ? null : { id: row.id, page: 1 } }),
                  } : undefined}
                  onOpen={() => setTarget({ candidate: row, entry: row })} />
                {isExpanded ? (
                  <div className={classes.members} id={memberListId} role="group" aria-label={t('cleanup.directoryMembers', { path: row.path })}>
                    {memberResults.isError ? <QueryError error={memberResults.error} retry={() => void memberResults.refetch()} /> : null}
                    {memberResults.data ? (
                      <PageControls page={memberPage} total={memberResults.data.total} pageSize={MEMBER_PAGE_SIZE}
                        label={t('cleanup.memberPages')} onChange={(next) => updateCleanup({ expanded: { id: row.id, page: next } })} />
                    ) : null}
                    {memberResults.isPending || memberResults.isPlaceholderData ? <Loader size="sm" role="status" aria-label={t('detail.loading')} /> : null}
                    {memberRows.length > 0 ? (
                      <ul className={classes.list}>
                        {memberRows.map((entry) => {
                          const covered = checked || selectedInDirectory.some((member) => containsMember(member, entry.path));
                          const memberChecked = covered || selectedMemberIds.has(entry.id);
                          return (
                            <li key={entry.id}>
                              <CleanupRow entry={entry}
                                selection={!entry.selectable ? undefined : {
                                  checked: memberChecked,
                                  indeterminate: !memberChecked && selectedInDirectory.some((member) => containsMember(entry, member.path)),
                                  covered,
                                  onChange: (next) => toggleMember(row, entry, next),
                                }}
                                onOpen={() => setTarget({ candidate: row, entry, memberId: entry.id })} />
                            </li>
                          );
                        })}
                      </ul>
                    ) : null}
                  </div>
                ) : null}
              </li>
            );
          })}
        </ul>
      ) : null}
      <CleanupPreviewDialog jobId={job.id} target={target} onClose={() => setTarget(null)} />
      {copyDialog}
    </section>
  );
}
