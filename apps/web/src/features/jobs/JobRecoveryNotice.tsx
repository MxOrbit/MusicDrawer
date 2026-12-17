import { Alert, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { isJobInterrupted, type Job } from '../../api/types';
import { FileErrorList } from './FileDiagnostics';
import { reasonLabel } from './labels';

export function JobRecoveryNotice({ job }: { job: Job }) {
  const { t } = useTranslation();
  const unavailable = job.recovery === 'unavailable';
  const unavailableText = t(job.kind === 'workflow' ? 'workflow.continueUnavailable' : 'workflow.jobContinueUnavailable');
  if (isJobInterrupted(job)) {
    return (
      <Alert color="orange" title={t('jobStatus.interrupted')} role="status">
        {job.reason ? <Text size="sm">{reasonLabel(t, job.reason)}</Text> : null}
        {job.failure ? <FileErrorList errors={[job.failure]} /> : null}
        {job.reason === 'recovery_unavailable' ? <Text size="sm">{t('jobState.interrupted')}</Text> : null}
        {unavailable ? <Text size="sm">{unavailableText}</Text> : null}
      </Alert>
    );
  }
  if (job.state === 'cancelled' && unavailable && job.kind === 'workflow') {
    return <Text size="sm" c="dimmed">{unavailableText}</Text>;
  }
  return null;
}
