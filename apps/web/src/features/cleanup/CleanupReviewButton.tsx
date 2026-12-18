import { Button, Text } from '@mantine/core';
import { useIsMutating, useMutation, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import { errorLabel } from '../jobs/labels';
import { refreshCleanup } from './queries';

export function CleanupReviewButton({ jobId, operation }: { jobId: string; operation: string }) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const mutationKey = ['review-cleanup-operation', jobId, operation];
  const review = useMutation({
    mutationKey,
    mutationFn: () => api.reviewCleanupOperation(jobId, operation),
    onSettled: () => refreshCleanup(queryClient, jobId),
  });
  const pending = useIsMutating({ mutationKey, exact: true }) > 0;

  return (
    <>
      <Button size="compact-xs" variant="subtle" loading={pending} onClick={() => review.mutate()}>
        {t('cleanup.reviewOperation')}
      </Button>
      {review.isError ? (
        <Text c="red" size="xs" role="alert">
          {review.error instanceof ApiError ? errorLabel(t, review.error) : t('cleanup.reviewFailed')}
        </Text>
      ) : null}
    </>
  );
}
