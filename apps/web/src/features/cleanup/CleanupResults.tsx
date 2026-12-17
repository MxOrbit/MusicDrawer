import { Button, Group, Loader, NativeSelect, Text, TextInput } from '@mantine/core';
import { useDebouncedValue } from '@mantine/hooks';
import { IconSearch } from '@tabler/icons-react';
import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query';
import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { isCleanupOperationActive, type CleanupCandidate, type CleanupEntry, type CleanupFilters, type CleanupStatus, type CleanupSummary } from '../../api/cleanup';
import { ApiError } from '../../api/errors';
import { isJobActive, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { jobView, useViewState, useViewStore } from '../console/viewStore';
import { useCopyPaths } from '../files/copy';
import { errorLabel } from '../jobs/labels';
import { useQueue } from '../queue/QueueProvider';
import { CleanupConfirmDialog } from './CleanupConfirmDialog';
import { CleanupOperationDetails } from './CleanupOperations';
import { PageControls, QueryError } from './CleanupPaging';
import { CleanupPreviewDialog, type PreviewTarget } from './CleanupPreviewDialog';
import { CleanupRow } from './CleanupRow';
import { snapshotCleanup, type CleanupConfirmation } from './confirmation';
import { CLEANUP_CATEGORIES, CLEANUP_REASONS, CLEANUP_STATUSES } from './options';
import { cleanupKeys, CLEANUP_POLL_MS, useCleanupOperations } from './queries';
import { containsMember, EMPTY_CLEANUP_VIEW, type CleanupMemberSelection, type CleanupView } from './view';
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
    cleaned_automatically: summary.cleaned_automatically,
    cleaned_manually: summary.cleaned_manually,
    invalidated: summary.invalidated,
    failed: summary.failed,
  };
  return (
    <div className={classes.summary} aria-label={t('cleanup.scanSummary')} role="group">
      <Text size="sm" fw={600}>{t('cleanup.found', { number: summary.found })}</Text>
      {CLEANUP_STATUSES.map((entry) => (
        <Button key={entry} size="compact-sm" variant={status === entry ? 'light' : 'default'}
          aria-pressed={status === entry} onClick={() => onStatus(status === entry ? null : entry)}>
          {t(`cleanup.status.${entry}`)} · {format.number(counts[entry])}
        </Button>
      ))}
      <Text size="sm">{t('cleanup.knownSize', { size: format.fileSize(summary.bytes) })}</Text>
      {summary.unknown_bytes > 0 ? <Text size="sm" c="dimmed">{t('cleanup.unknownCount', { number: summary.unknown_bytes })}</Text> : null}
      <Text size="sm">{t('cleanup.freed', { size: format.fileSize(summary.freed_bytes) })}</Text>
      {summary.unknown_freed_bytes > 0 ? <Text size="sm" c="dimmed">{t('cleanup.unknownFreedCount', { number: summary.unknown_freed_bytes })}</Text> : null}
    </div>
  );
}

function memberSelection(candidate: CleanupCandidate, entry: CleanupEntry): CleanupMemberSelection {
  return { candidate: candidate.id, id: entry.id, path: entry.path, kind: entry.kind, preview: entry.preview };
}

/** The scan's paged results and subsequent manual cleanup operations. */
export function CleanupResults({ job }: { job: Job }) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const view = jobView(job.id);
  const store = useViewStore();
  const { graph } = useQueue();
  const [state, update] = useViewState(view);
  const cleanup = state.cleanup ?? EMPTY_CLEANUP_VIEW;
  const [search] = useDebouncedValue(state.search.trim(), 250);
  const searchPending = state.search.trim() !== search;
  const filters: CleanupFilters = {
    search: search || undefined,
    category: cleanup.category ?? undefined,
    status: cleanup.status ?? undefined,
    reason: cleanup.reason ?? undefined,
  };
  const { page, expanded, members } = cleanup;
  const active = isJobActive(job);
  const manualNodes = (graph.byJob.get(job.id) ?? []).filter((node) => node.cleanup_operation);
  const operations = useCleanupOperations(job.id, !active, manualNodes.length > 0);
  const manualOperations = operations.data?.pages.flatMap((operationPage) => operationPage.items) ?? [];
  const poll = active || manualNodes.length > 0 || manualOperations.some(isCleanupOperationActive);
  const results = useQuery({
    queryKey: [...cleanupKeys.candidates(job.id), filters, page],
    queryFn: ({ signal }) => api.listCleanupCandidates(job.id, { ...filters, offset: (page - 1) * PAGE_SIZE, limit: PAGE_SIZE }, signal),
    placeholderData: keepPreviousData,
    refetchInterval: poll ? CLEANUP_POLL_MS : false,
    retry: false,
  });
  const data = results.data;
  const loadingResults = searchPending || results.isPending || results.isPlaceholderData;
  const rows = loadingResults ? [] : data?.items ?? [];
  const expandedRow = rows.find((row) => row.id === expanded?.id);
  const expandedId = expandedRow?.id ?? '';
  const memberPage = expanded?.page ?? 1;
  const resultStatus = filters.status === 'cleaned_automatically' || filters.status === 'cleaned_manually'
    || filters.status === 'invalidated' || filters.status === 'failed' ? filters.status : undefined;
  const matchesFolder = (!resultStatus || expandedRow?.status === resultStatus)
    && (!filters.reason || expandedRow?.result?.reason === filters.reason);
  const memberStatus = matchesFolder ? undefined : resultStatus;
  const memberReason = matchesFolder ? undefined : filters.reason;
  const memberResults = useQuery({
    queryKey: [...cleanupKeys.members(job.id), expandedId, memberPage, memberStatus, memberReason],
    queryFn: ({ signal }) => api.listCleanupMembers(job.id, expandedId, {
      offset: (memberPage - 1) * MEMBER_PAGE_SIZE, limit: MEMBER_PAGE_SIZE, status: memberStatus, reason: memberReason,
    }, signal),
    enabled: expandedId !== '',
    placeholderData: (previous, query) => query?.queryKey[3] === expandedId
      && query.queryKey[5] === memberStatus && query.queryKey[6] === memberReason ? previous : undefined,
    refetchInterval: poll ? CLEANUP_POLL_MS : false,
    retry: false,
  });
  const memberListId = useId();
  const operationsId = useId();
  const selected = new Set(state.selected);
  const selectedInDirectory = members.filter(({ candidate }) => candidate === expandedId);
  const selectedMemberIds = new Set(selectedInDirectory.map(({ id }) => id));
  const memberParents = new Set(members.map(({ candidate }) => candidate));
  const count = selected.size + members.length;
  const [target, setTarget] = useState<PreviewTarget | null>(null);
  const [confirmation, setConfirmation] = useState<CleanupConfirmation | null>(null);
  const [notice, setNotice] = useState('');
  const [selectionError, setSelectionError] = useState('');
  const [selecting, setSelecting] = useState(false);
  const selectionRequest = useRef<AbortController | null>(null);
  const { copy, dialog: copyDialog } = useCopyPaths(setNotice);
  const ready = !loadingResults && data !== undefined && (!expandedId || memberResults.isSuccess || memberResults.isError);
  const selectableStatus = !filters.status || filters.status === 'pending' || filters.status === 'needs_confirmation';
  const automatic = data?.summary.automatic;

  const revision = useRef(job.revision);
  useEffect(() => {
    if (revision.current !== job.revision) {
      revision.current = job.revision;
      void queryClient.invalidateQueries({ queryKey: cleanupKeys.job(job.id) });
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

  function changeFilters(patch: Pick<Partial<CleanupView>, 'category' | 'status' | 'reason'>) {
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

  useEffect(() => {
    const inactive = new Set(loadingResults ? [] : data?.items.filter((entry) => !entry.selectable).map(({ id }) => id));
    const inactiveMembers = new Set(memberResults.isPlaceholderData ? []
      : memberResults.data?.items.filter((entry) => !entry.selectable).map(({ id }) => id));
    const current = store.read(view);
    const options = current.cleanup ?? EMPTY_CLEANUP_VIEW;
    const nextSelected = current.selected.filter((id) => !inactive.has(id));
    const nextMembers = options.members.filter((member) => member.candidate !== expandedId || !inactiveMembers.has(member.id));
    if (nextSelected.length !== current.selected.length || nextMembers.length !== options.members.length) {
      update({ selected: nextSelected, cleanup: { ...options, members: nextMembers } });
    }
  }, [data, expandedId, loadingResults, memberResults.data, memberResults.isPlaceholderData, store, update, view]);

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
    if (selectionRequest.current || searchPending || !selectableStatus) return;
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
    if (checked) selectedMembers.push(memberSelection(candidate, entry));
    updateCleanup({ members: selectedMembers });
  }

  const visiblePaths = rows.filter(({ id, selectable }) => selectable && selected.has(id)).map(({ path }) => path);
  const memberRows = memberResults.isPlaceholderData ? [] : memberResults.data?.items ?? [];
  for (const entry of memberRows) {
    if (selectedMemberIds.has(entry.id)) visiblePaths.push(entry.path);
  }

  function confirmCandidates(ids: readonly string[], selectedMembers: readonly CleanupMemberSelection[]) {
    if (active) return;
    stopSelectionRequest();
    const snapshot = snapshotCleanup(ids, selectedMembers, rows);
    if (snapshot.request.items.length > 0) setConfirmation(snapshot);
  }

  function accepted(snapshot: CleanupConfirmation) {
    const candidates = new Set(snapshot.request.items.filter((item) => item.member_id == null).map((item) => item.candidate_id));
    const current = store.read(view);
    const options = current.cleanup ?? EMPTY_CLEANUP_VIEW;
    update({
      selected: current.selected.filter((id) => !candidates.has(id)),
      cleanup: {
        ...options,
        members: options.members.filter((member) => !candidates.has(member.candidate)
          && !snapshot.members.some((target) => target.candidate === member.candidate
            && (target.id === member.id || containsMember(target, member.path)))),
      },
    });
    setNotice(t('cleanup.submitted'));
    setConfirmation(null);
  }

  return (
    <section aria-label={t('cleanup.results')} className={classes.results}>
      {automatic ? <CleanupOperationDetails jobId={job.id} operation={automatic} automatic />
        : job.state === 'running' && job.stages.length === 0 ? <Text size="sm" role="status">{t('cleanup.scanning')}</Text> : null}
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
        <NativeSelect size="sm" label={t('cleanup.filterReason')} value={cleanup.reason ?? ''}
          data={[{ value: '', label: t('cleanup.allReasons') }, ...CLEANUP_REASONS.map((value) => ({
            value, label: t(value === 'dependency_blocked' ? 'outcome.blocked' : `cleanup.resultReason.${value}`),
          }))]}
          onChange={(event) => changeFilters({ reason: CLEANUP_REASONS.find((value) => value === event.currentTarget.value) ?? null })} />
      </div>

      <div className={classes.selection}>
        <Group gap="xs">
          <Button size="compact-sm" variant="light" loading={selecting}
            disabled={loadingResults || results.isError || !data?.total || !selectableStatus}
            onClick={() => void selectMatching()}>{t('cleanup.selectMatching')}</Button>
          {count > 0 ? (
            <>
              {!active ? (
                <Button size="compact-sm" color="red" variant="light" aria-haspopup="dialog" disabled={selecting}
                  onClick={() => confirmCandidates(state.selected, members)}>{t('cleanup.cleanSelected')}</Button>
              ) : null}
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
          {manualOperations.length > 0 ? (
            <Button size="compact-sm" variant="subtle" component="a" href={`#${operationsId}`}>{t('cleanup.manualOperations')}</Button>
          ) : null}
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
        <Text className={classes.empty} size="sm" role="status">{t(active ? 'fileList.resultsAppear' : filters.search || filters.category || filters.status || filters.reason ? 'fileList.noMatches' : 'cleanup.noResults')}</Text>
      ) : null}
      {rows.length > 0 ? (
        <ul className={classes.list}>
          {rows.map((row) => {
            const checked = selected.has(row.id);
            const isExpanded = expandedId === row.id;
            const canSelect = row.selectable && selectableStatus
              && (!filters.reason || row.result?.reason === filters.reason);
            return (
              <li key={row.id}>
                <CleanupRow entry={row} candidate={row}
                  selection={!canSelect ? undefined : {
                    checked,
                    indeterminate: !checked && memberParents.has(row.id),
                    onChange: (next) => toggleCandidate(row, next),
                  }}
                  expansion={row.member_count > 0 ? {
                    open: isExpanded,
                    controls: isExpanded ? memberListId : undefined,
                    onChange: () => updateCleanup({ expanded: isExpanded ? null : { id: row.id, page: 1 } }),
                  } : undefined}
                  onCleanup={!active && canSelect ? () => confirmCandidates([row.id], []) : undefined}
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
                                selection={!entry.selectable || !selectableStatus ? undefined : {
                                  checked: memberChecked,
                                  indeterminate: !memberChecked && selectedInDirectory.some((member) => containsMember(entry, member.path)),
                                  covered,
                                  onChange: (next) => toggleMember(row, entry, next),
                                }}
                                onCleanup={!active && selectableStatus && entry.selectable ? () => confirmCandidates([], [memberSelection(row, entry)]) : undefined}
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
      {manualOperations.length > 0 || operations.isError ? (
        <section className={classes.operations} id={operationsId} aria-label={t('cleanup.manualOperations')} tabIndex={-1}>
          <Text component="h3" size="sm" fw={600}>{t('cleanup.manualOperations')}</Text>
          {operations.isError ? <QueryError error={operations.error} retry={() => void operations.refetch()} /> : null}
          {manualOperations.map((operation) => (
            <CleanupOperationDetails key={operation.id} jobId={job.id} operation={operation}
              node={manualNodes.find((node) => node.id === operation.id)} />
          ))}
          {operations.hasNextPage ? (
            <Group justify="center">
              <Button variant="default" loading={operations.isFetchingNextPage} onClick={() => void operations.fetchNextPage()}>
                {t('files.loadMore')}
              </Button>
            </Group>
          ) : null}
        </section>
      ) : null}
      {!active && confirmation ? (
        <CleanupConfirmDialog jobId={job.id} selection={confirmation} onClose={() => setConfirmation(null)}
          onAccept={() => accepted(confirmation)} />
      ) : null}
      <CleanupPreviewDialog jobId={job.id} target={target} onClose={() => setTarget(null)} />
      {copyDialog}
    </section>
  );
}
