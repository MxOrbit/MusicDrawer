import { Button, Group, Stack, Text } from '@mantine/core';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import { errorLabel } from '../jobs/labels';
import { cleanupKeys, refreshCleanup } from './queries';

export function CleanupReview({ jobId, operation }: { jobId: string; operation: string }) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const inspection = useQuery({
    queryKey: [...cleanupKeys.job(jobId), 'review', operation],
    queryFn: ({ signal }) => api.inspectCleanupOperation(jobId, operation, signal),
    retry: false,
  });
  const review = useMutation({
    mutationFn: () => api.reviewCleanupOperation(jobId, operation),
    onSettled: () => refreshCleanup(queryClient, jobId),
  });
  const findings = inspection.data ?? [];
  const ready = findings.length > 0 && findings.every(({ state }) => state === 'ready');

  return (
    <Stack gap={4}>
      {inspection.isPending ? <Text size="xs" role="status">{t('detail.loading')}</Text> : null}
      {inspection.isError ? <Text size="xs" c="red" role="alert">{t('cleanup.reviewFailed')}</Text> : null}
      {findings.map(({ path, workspace, state }, index) => (
        <div key={JSON.stringify([path, workspace, index])}>
          <Text size="xs" fw={600}><bdi>/{path}</bdi></Text>
          {workspace && state !== 'ready' ? <Text size="xs" ff="monospace"><bdi>/{workspace}</bdi></Text> : null}
          <Text size="xs">{t(`cleanup.reviewState.${state}`)}</Text>
        </div>
      ))}
      <Group gap={6}>
        {ready ? (
          <Button size="compact-xs" variant="light" loading={review.isPending}
            disabled={inspection.isFetching} onClick={() => review.mutate()}>
            {t('cleanup.reviewOperation')}
          </Button>
        ) : null}
        <Button size="compact-xs" variant="subtle" loading={inspection.isFetching}
          disabled={review.isPending} onClick={() => void inspection.refetch()}>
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
