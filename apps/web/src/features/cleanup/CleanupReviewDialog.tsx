import { Button, Group, Loader, Stack, Text } from '@mantine/core';
import { keepPreviousData, useInfiniteQuery } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { Job } from '../../api/types';
import { MotionModal } from '../../app/MotionModal';
import { FileErrorList } from '../jobs/FileDiagnostics';
import { reasonLabel } from '../jobs/labels';
import { jobKeys } from '../jobs/queries';
import { CleanupItemResult } from './CleanupItemResult';
import { CleanupProtection } from './CleanupProtection';
import { QueryError } from './CleanupPaging';
import classes from './Cleanup.module.css';

const PAGE_SIZE = 50;

function TechnicalDetails({ children }: { children: ReactNode }) {
  const { t } = useTranslation();
  return <details><summary>{t('cleanup.recoveryGuide.technical')}</summary>{children}</details>;
}

export function CleanupReviewDialog({ job, onClose, onRescan }: {
  job: Job;
  onClose: () => void;
  onRescan?: () => void;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const count = job.reminders.needs_review;
  const hasAutomaticCleanup = (job.cleanup_scan?.auto_clean?.length ?? 0) > 0;
  // The scan records protected paths even after they leave its live queue scope.
  const review = useInfiniteQuery({
    queryKey: [...jobKeys.allItems(job.id), 'review-diagnostics', count],
    initialPageParam: 0,
    queryFn: ({ pageParam, signal }) => api.listJobDiagnostics(job.id, {
      q: '', conditions: [], outcomes: ['needs_review'],
    }, pageParam, PAGE_SIZE, signal),
    getNextPageParam: ({ rows }, _pages, offset) => rows.length === PAGE_SIZE ? offset + PAGE_SIZE : undefined,
    enabled: count > 0,
    placeholderData: keepPreviousData,
    retry: false,
  });
  const automatic = useInfiniteQuery({
    queryKey: [...jobKeys.allItems(job.id), 'review-automatic-cleanup', count],
    initialPageParam: 0,
    queryFn: ({ pageParam, signal }) => api.listCleanupCandidates(job.id, {
      status: 'failed', reason: 'interrupted', offset: pageParam, limit: PAGE_SIZE,
    }, signal),
    getNextPageParam: ({ items, total }, _pages, offset) =>
      items.length > 0 && offset + items.length < total ? offset + items.length : undefined,
    enabled: count > 0 && hasAutomaticCleanup,
    placeholderData: keepPreviousData,
    retry: false,
  });
  const reviewsById = new Map(review.data?.pages.flatMap(({ rows }) => rows.map((row) => [row.file.id, row] as const)));
  const operation = automatic.data?.pages[0]?.summary.automatic;
  const showOperation = operation?.status === 'interrupted' || (operation?.error != null && operation.failed > 0);
  const automaticResults = new Map(automatic.data?.pages
    .flatMap(({ items }) => items)
    .filter(({ result }) => result?.operation_id === job.id && result.outcome === 'failed' && result.reason === 'interrupted')
    .map((item) => [item.id, item] as const));
  const operationError = operation?.error;
  const showOperationError = operationError && ![...automaticResults.values()].some(({ result }) => result?.detail === operationError);
  const loading = count > 0 && (review.isPending || (hasAutomaticCleanup && automatic.isPending));
  const pathsMissing = review.isSuccess && !review.isPlaceholderData && !review.hasNextPage
    && (!hasAutomaticCleanup || (automatic.isSuccess && !automatic.isPlaceholderData && !automatic.hasNextPage))
    && reviewsById.size === 0 && automaticResults.size === 0;

  return (
    <MotionModal opened onClose={onClose} title={t('outcome.needsReview')} size="lg"
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}>
      <Stack gap="sm">
        {count === 0 ? <Text size="sm" role="status">{t('cleanup.matchCount', { total: 0 })}</Text> : null}
        {loading ? <Group justify="center" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group> : null}
        {review.isError && !review.isFetchNextPageError ? <QueryError error={review.error} retry={() => void review.refetch()} /> : null}
        {count > 0 && reviewsById.size > 0 ? (
          <ul className={classes.operationItems}>
            {[...reviewsById.values()].map(({ file: { id, result }, details }) => (
              <li key={id}>
                <Text size="sm" ff="monospace" fw={600}><bdi>{result.path ? `/${result.path}` : t('directoryPicker.root')}</bdi></Text>
                {result.reason === 'recovery_unavailable' ? (
                  <CleanupProtection scanId={job.id} sources={details.recovery_sources ?? []}
                    path={result.path} onClose={onClose} onRescan={onRescan} />
                ) : result.reason ? <Text size="sm">{reasonLabel(t, result.reason)}</Text> : null}
                {details.file_errors.length > 0
                  ? <TechnicalDetails><FileErrorList errors={details.file_errors} /></TechnicalDetails> : null}
              </li>
            ))}
          </ul>
        ) : null}
        {review.isFetchNextPageError ? <QueryError error={review.error} retry={() => void review.fetchNextPage()} /> : null}
        {count > 0 && review.hasNextPage && !review.isFetchNextPageError ? (
          <Group justify="center">
            <Button variant="default" loading={review.isFetchingNextPage} disabled={review.isFetching}
              onClick={() => void review.fetchNextPage()}>
              {t('files.loadMore')}
            </Button>
          </Group>
        ) : null}
        {automatic.isError && !automatic.isFetchNextPageError ? <QueryError error={automatic.error} retry={() => void automatic.refetch()} /> : null}
        {count > 0 && showOperation ? (
          <Stack gap="xs" component="section" aria-label={t('cleanup.automaticStage')}>
            <Text component="h3" size="sm" fw={600}>{t('cleanup.automaticStage')}</Text>
            <CleanupProtection scanId={job.id} sources={[job.id]} path={job.directory}
              onClose={onClose} onRescan={onRescan} />
            {showOperationError ? (
              <TechnicalDetails><Text size="sm" className={classes.detailPath}><bdi>{operationError}</bdi></Text></TechnicalDetails>
            ) : null}
            {automaticResults.size > 0 ? (
              <ul className={classes.operationItems}>
                {[...automaticResults.values()].map(({ id, path, result }) => (
                  <li key={id}>
                    <Text size="sm" ff="monospace" fw={600}><bdi>{path ? `/${path}` : t('directoryPicker.root')}</bdi></Text>
                    {result ? <TechnicalDetails><CleanupItemResult result={result} path={path} /></TechnicalDetails> : null}
                  </li>
                ))}
              </ul>
            ) : null}
            {automatic.isFetchNextPageError ? <QueryError error={automatic.error} retry={() => void automatic.fetchNextPage()} /> : null}
            {automatic.hasNextPage && !automatic.isFetchNextPageError ? (
              <Group justify="center">
                <Button variant="default" loading={automatic.isFetchingNextPage} disabled={automatic.isFetching}
                  onClick={() => void automatic.fetchNextPage()}>{t('files.loadMore')}</Button>
              </Group>
            ) : null}
          </Stack>
        ) : null}
        {count > 0 && job.failure && job.failure.message !== operation?.error
          && (job.reason === 'cleanup_conflict' || pathsMissing) ? <TechnicalDetails><FileErrorList errors={[job.failure]} /></TechnicalDetails> : null}
        {pathsMissing ? <Text size="sm" c="dimmed">{t('cleanup.reviewPathsUnavailable')}</Text> : null}
      </Stack>
    </MotionModal>
  );
}
