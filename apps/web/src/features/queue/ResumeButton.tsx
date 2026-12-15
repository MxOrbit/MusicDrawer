import { Alert, Button, Group, Text } from '@mantine/core';
import { IconPlayerPlay } from '@tabler/icons-react';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { Job } from '../../api/types';
import { applyJobSnapshot, jobKeys } from '../jobs/queries';
import { errorLabel } from '../jobs/labels';

/** Continues the unfinished files of a job the server says it can resume. */
export function ResumeButton({ job, onResumed, compact = false }: { job: Job; onResumed?: (job: Job) => void; compact?: boolean }) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const resume = useMutation({
    mutationFn: () => api.resumeJob(job.id),
    onSuccess: (resumed) => {
      for (const cancellation of queryClient.getMutationCache().findAll({ mutationKey: jobKeys.cancel(job.id), exact: true })) {
        queryClient.getMutationCache().remove(cancellation);
      }
      applyJobSnapshot(queryClient, resumed, true);
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      void queryClient.invalidateQueries({ queryKey: jobKeys.detail(job.id) });
      onResumed?.(resumed);
    },
  });

  if (job.kind === 'cleanup_scan' || !job.can_resume || (job.status !== 'cancelled' && job.status !== 'interrupted')) {
    return null;
  }
  return (
    <>
      <Group gap="xs" align="center">
        <Button
          size="compact-sm"
          variant={compact ? 'default' : 'filled'}
          leftSection={<IconPlayerPlay size={14} aria-hidden />}
          loading={resume.isPending}
          onClick={() => resume.mutate()}
          aria-description={compact ? t('jobState.resumeHint') : undefined}
          title={t('jobState.resumeHint')}
        >
          {t('jobState.resume')}
        </Button>
        {compact ? null : <Text size="xs" c="dimmed">{t('jobState.resumeHint')}</Text>}
      </Group>
      {resume.isError ? (
        <Alert color="red" role="alert" p="xs">
          {resume.error instanceof ApiError ? errorLabel(t, resume.error) : t('jobState.resumeFailed')}
        </Alert>
      ) : null}
    </>
  );
}
