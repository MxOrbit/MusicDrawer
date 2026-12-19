import { Button, Group, Stack, Text } from '@mantine/core';
import { useQueries, useQueryClient } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { useApi } from '../../api/ApiProvider';
import type { components } from '../../api/schema';
import { CleanupReview } from './CleanupReview';
import { QueryError } from './CleanupPaging';
import { CLEANUP_POLL_MS } from './queries';

type Source = components['schemas']['CleanupRecoverySource'];

function operationLabel(source: Source) {
  switch (source.kind) {
    case 'manual_cleanup': return 'cleanup.manualOperation';
    case 'automatic_cleanup': return source.library_delete ? 'jobKind.library_delete' : 'cleanup.automaticStage';
    case 'duplicate_deletion': return 'queue.duplicateDeletion';
    default: return null;
  }
}

function jobHref(source: Exclude<Source, { kind: 'unknown' }>) {
  if ('workflow_step' in source && source.workflow_step) {
    return `/jobs/${encodeURIComponent(source.workflow_step.run_id)}?step=${source.workflow_step.ordinal}`;
  }
  return `/jobs/${encodeURIComponent(source.job_id)}`;
}

export function CleanupProtection({ scanId, sources, path, onClose, onRescan }: {
  scanId: string;
  sources: string[];
  path: string;
  onClose: () => void;
  onRescan?: () => void;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const [opened, setOpened] = useState<string[]>([]);
  const ownCleanup = sources.length === 1 && sources[0] === scanId;
  const queries = useQueries({
    queries: sources.map((source) => ({
      queryKey: ['cleanup-recovery', source, scanId, path],
      queryFn: ({ signal }: { signal: AbortSignal }) => api.getCleanupRecoverySource(scanId, source, path, signal),
      refetchInterval: (query: { state: { data: Source | undefined } }) => {
        const current = query.state.data;
        return current && 'state' in current && current.state === 'pending' ? CLEANUP_POLL_MS : false;
      },
      retry: false,
    })),
  });
  const resolved = queries.length > 0 && queries.every(({ data, isError }) =>
    !isError && data && 'state' in data && data.state === 'resolved');

  function accepted(id: string) {
    const queryKey = ['cleanup-recovery', id];
    void queryClient.cancelQueries({ queryKey });
    queryClient.setQueriesData<Source>({ queryKey }, (source) =>
      source?.kind === 'manual_cleanup' && source.state === 'needs_review'
        ? { ...source, state: 'pending' } : source);
    void queryClient.invalidateQueries({ queryKey });
  }

  return (
    <Stack gap={4}>
      {ownCleanup && !resolved ? <Text size="sm">{t('cleanup.resultReason.interrupted')}</Text> : null}
      {!ownCleanup && !resolved ? (
        <>
          <Text size="sm" fw={600}>{t('cleanup.recoveryGuide.protected')}</Text>
          <Text size="sm">{t('cleanup.recoveryGuide.skipped')}</Text>
        </>
      ) : null}
      {sources.length === 0 ? <Text size="sm">{t('cleanup.recoveryGuide.unavailable')}</Text> : null}
      {queries.map((query, index) => {
        const id = sources[index]!;
        const source = query.data;
        const expanded = opened.includes(id);
        if (query.isError) return <QueryError key={id} error={query.error} retry={() => void query.refetch()} />;
        if (!source) return <Text key={id} size="xs" role="status">{t('detail.loading')}</Text>;
        if (source.kind === 'unknown') {
          return (
            <Stack key={id} gap={4}>
              <Text size="sm">{t('cleanup.recoveryGuide.unavailable')}</Text>
              <Button size="compact-xs" variant="subtle" onClick={() => void query.refetch()}>{t('cleanup.reviewRefresh')}</Button>
            </Stack>
          );
        }
        const state = source.state;
        const label = operationLabel(source);
        const cleanupReview = (source.kind === 'manual_cleanup' || source.kind === 'automatic_cleanup')
          && source.state === 'needs_review';
        const duplicate = source.kind === 'duplicate_deletion' && state === 'needs_review';
        const canOpen = cleanupReview || duplicate;
        return (
          <Stack key={id} gap={4}>
            {label && !ownCleanup ? <Text size="sm" fw={600}>{t(label)}</Text> : null}
            {state === 'pending' ? <Text size="sm" role="status">{t('cleanup.recoveryGuide.pending')}</Text> : null}
            {resolved && index === 0 ? <Text size="sm" role="status">{t('cleanup.recoveryGuide.resolved')}</Text> : null}
            {!ownCleanup && !canOpen && state !== 'pending' && state !== 'resolved'
              ? <Text size="sm">{t('cleanup.recoveryGuide.manualOnly')}</Text> : null}
            <Group gap="xs">
              {canOpen ? (
                <Button size="compact-xs" aria-expanded={expanded} onClick={() => setOpened(
                  expanded ? opened.filter((value) => value !== id) : [...opened, id],
                )}>
                  {t('cleanup.recoveryGuide.handle')}
                </Button>
              ) : null}
              {source.job_id !== scanId ? (
                <Button size="compact-xs" variant="subtle" component={Link} to={jobHref(source)} onClick={onClose}>
                  {t('cleanup.recoveryGuide.relatedTask')}
                </Button>
              ) : null}
              {!cleanupReview && state !== 'resolved' ? (
                <Button size="compact-xs" variant="subtle" loading={query.isFetching} onClick={() => void query.refetch()}>
                  {t('cleanup.reviewRefresh')}
                </Button>
              ) : null}
            </Group>
            {cleanupReview && expanded ? (
              <>
                {!ownCleanup && source.kind === 'automatic_cleanup' ? <Text size="sm">{t('cleanup.recoveryGuide.manualOnly')}</Text> : null}
                <CleanupReview
                  jobId={source.job_id}
                  operation={source.operation_id}
                  readOnly={source.kind === 'automatic_cleanup'}
                  onAccepted={() => accepted(id)}
                  onRecheck={() => void query.refetch()}
                />
              </>
            ) : null}
            {duplicate && expanded ? (
              <Stack gap={4}>
                <ul aria-label={t('duplicates.list')}>
                  {source.paths.map((file) => <li key={file}><bdi>/{file}</bdi></li>)}
                </ul>
                <Text size="sm">{t('cleanup.recoveryGuide.manualOnly')}</Text>
                <details>
                  <summary>{t('cleanup.recoveryGuide.technical')}</summary>
                  <Text size="xs" ff="monospace"><bdi>{source.operation_id}</bdi></Text>
                  <Text size="xs" ff="monospace"><bdi>{source.group_id}</bdi></Text>
                </details>
              </Stack>
            ) : null}
          </Stack>
        );
      })}
      {resolved && onRescan ? <Button size="compact-xs" onClick={onRescan}>{t('cleanup.scanAgain')}</Button> : null}
    </Stack>
  );
}
