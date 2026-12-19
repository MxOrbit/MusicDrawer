import { Button, Group, Stack, Text } from '@mantine/core';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import { errorLabel } from '../jobs/labels';
import { cleanupKeys, refreshCleanup } from './queries';

export function CleanupReview({ jobId, operation, onAccepted, onRecheck, readOnly = false }: {
  jobId: string;
  operation: string;
  onAccepted?: () => void;
  onRecheck?: () => void;
  readOnly?: boolean;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const inspection = useQuery({
    queryKey: [...cleanupKeys.job(jobId), 'review', operation],
    queryFn: ({ signal }) => api.inspectCleanupOperation(jobId, operation, signal),
    retry: false,
    staleTime: 0,
    refetchOnMount: 'always',
  });
  const review = useMutation({
    mutationFn: () => api.reviewCleanupOperation(jobId, operation),
    onSuccess: onAccepted,
    onSettled: () => refreshCleanup(queryClient, jobId),
  });
  const findings = inspection.data ?? [];
  const ready = inspection.isSuccess && !inspection.isFetching && findings.length > 0 && findings.every(({ state }) => state === 'ready');

  return (
    <Stack gap={4}>
      {inspection.isPending ? <Text size="xs" role="status">{t('detail.loading')}</Text> : null}
      {inspection.isError ? <Text size="xs" c="red" role="alert">{t('cleanup.reviewFailed')}</Text> : null}
      {inspection.isSuccess && findings.length === 0 && !review.isSuccess
        ? <Text size="xs" role="status">{t('cleanup.recoveryGuide.noEvidence')}</Text> : null}
      {review.isSuccess ? <Text size="xs" role="status">{t('cleanup.recoveryGuide.pending')}</Text> : null}
      {inspection.isSuccess ? findings.map(({ path, workspace, state }, index) => (
        <div key={JSON.stringify([path, workspace, index])}>
          <Text size="xs">{t('cleanup.recoveryGuide.original')} <bdi>/{path}</bdi></Text>
          {workspace && state !== 'ready' ? (
            <Text size="xs">{t('cleanup.recoveryGuide.staging')} <bdi>/{workspace}</bdi></Text>
          ) : null}
          {readOnly && state === 'ready' ? null : <Text size="xs">{t(`cleanup.reviewState.${state}`)}</Text>}
        </div>
      )) : null}
      <Group gap={6}>
        {ready && !readOnly && !review.isSuccess ? (
          <Button size="compact-xs" variant="light" loading={review.isPending}
            onClick={() => review.mutate()}>
            {t('cleanup.reviewOperation')}
          </Button>
        ) : null}
        <Button size="compact-xs" variant="subtle" loading={inspection.isFetching}
          disabled={review.isPending} onClick={() => {
            review.reset();
            onRecheck?.();
            void inspection.refetch();
          }}>
          {t('cleanup.reviewRefresh')}
        </Button>
      </Group>
      {review.isError ? (
        <Text c="red" size="xs" role="alert">
          {review.error instanceof ApiError ? errorLabel(t, review.error) : t('cleanup.reviewFailed')}
        </Text>
      ) : null}
    </Stack>
  );
}
