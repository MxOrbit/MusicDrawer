import { Alert, Button, Group, Loader, Stack, Text, Title } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { useJobAttempts } from './workflowQueries';

export function JobAttempts({ job, heading = true }: { job: Pick<Job, 'id' | 'state'>; heading?: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const attempts = useJobAttempts(job);
  if (attempts.isError && attempts.data === undefined) {
    return (
      <Alert color="red" role="alert" p="xs">
        <Group justify="space-between">
          <Text size="sm">{t('workflow.attemptsFailed')}</Text>
          <Button size="compact-sm" variant="default" onClick={() => void attempts.refetch()}>{t('detail.retry')}</Button>
        </Group>
      </Alert>
    );
  }
  if (attempts.isPending && !heading) {
    return <Loader size="xs" role="status" aria-label={t('detail.loading')} />;
  }
  if (!attempts.data?.length) return null;
  return (
    <section aria-label={t('workflow.attempts')}>
      {heading ? <Title order={3} size="h6">{t('workflow.attempts')}</Title> : null}
      <Stack component="ol" gap="xs" pl="lg">
        {attempts.data.map(({ number, reason, started_at }) => (
          <li key={number}>
            <Text size="sm" fw={600}>{t('workflow.attemptNumber', { number })}</Text>
            <Text size="sm">{t(`workflow.attemptReason.${reason}`, { defaultValue: reason })}</Text>
            <Text size="xs" c="dimmed">
              {started_at == null ? t('workflow.attemptPending') : (
                <time dateTime={new Date(started_at).toISOString()}>{format.dateTime(started_at)}</time>
              )}
            </Text>
          </li>
        ))}
      </Stack>
    </section>
  );
}
