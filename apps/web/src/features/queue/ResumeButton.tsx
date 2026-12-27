import { Alert, Button, Group, Text } from '@mantine/core';
import { IconPlayerPlay } from '@tabler/icons-react';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { Job } from '../../api/types';
import { applyJobSnapshot, jobKeys } from '../jobs/queries';
import { errorLabel } from '../jobs/labels';

export function ResumeButton({ job, restartStepName, onResumed, compact = false }: {
  job: Job;
  restartStepName?: string;
  onResumed?: (job: Job) => void;
  compact?: boolean;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const resume = useMutation({
    mutationFn: () => api.resumeJob(job.id),
    onSuccess: async (resumed) => {
      await Promise.all([
        queryClient.cancelQueries({ queryKey: jobKeys.detail(job.id) }),
        queryClient.cancelQueries({ queryKey: jobKeys.list }),
        queryClient.cancelQueries({ queryKey: jobKeys.queue }),
      ]);
      applyJobSnapshot(queryClient, resumed, true);
      onResumed?.(resumed);
    },
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      void queryClient.invalidateQueries({ queryKey: jobKeys.detail(job.id) });
      void queryClient.invalidateQueries({ queryKey: jobKeys.queue });
    },
  });

  if (job.kind === 'library_delete' || !job.can_resume || !job.recovery || job.recovery === 'unavailable') {
    return null;
  }
  const workflow = job.kind === 'workflow';
  const restarting = job.recovery === 'restart';
  const scan = job.kind === 'scan' || job.kind === 'cleanup_scan' || job.kind === 'find_duplicates';
  const restartLabel = scan ? 'workflow.restartScan' : 'workflow.restartJob';
  const title = t(workflow ? 'workflow.continueRun' : restarting ? restartLabel : 'jobState.resume');
  let hint = t(workflow ? 'workflow.continueRunHint' : 'jobState.resumeHint');
  if (restarting) {
    hint = restartStepName ? t('workflow.restartStep', { step: restartStepName })
      : t(workflow ? 'workflow.continueRunRestartHint' : scan ? 'workflow.restartScanHint' : 'workflow.restartJobHint');
  }
  // The cancelled duplicate summary already explains that the scan starts over.
  const showHint = (!compact || restarting) && !(job.kind === 'find_duplicates' && job.state === 'cancelled' && restarting);
  return (
    <>
      <Group gap="xs" align="center">
        <Button
          size="compact-sm"
          variant={compact ? 'default' : 'filled'}
          leftSection={<IconPlayerPlay size={14} aria-hidden />}
          loading={resume.isPending}
          onClick={() => resume.mutate()}
          aria-description={hint}
        >
          {title}
        </Button>
        {showHint ? <Text size="xs" c="dimmed">{hint}</Text> : null}
      </Group>
      {resume.isError ? (
        <Alert color="red" role="alert" p="xs">
          {resume.error instanceof ApiError ? errorLabel(t, resume.error) : t('jobState.resumeFailed')}
        </Alert>
      ) : null}
    </>
  );
}
