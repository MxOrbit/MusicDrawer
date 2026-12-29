import { Anchor, CloseButton, Group, Loader, Text } from '@mantine/core';
import { useQueryClient } from '@tanstack/react-query';
import { useEffect } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { isJobActive, processedCount, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { JobStream } from '../jobs/JobStreams';
import { progressLabel, reasonLabel, runStatusLabel } from '../jobs/labels';
import { useReasonCounts } from '../jobs/queries';
import classes from './FileBrowser.module.css';
import { libraryKeys } from './queries';

/** The run describes what was written. The list below keeps showing what is currently missing. */
export function FillResultNotice({ job, onDismiss }: { job: Job; onDismiss: () => void }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const client = useQueryClient();
  const active = isJobActive(job);
  const counts = useReasonCounts(job, job.updated < processedCount(job)).data;

  useEffect(() => {
    // A short job can finish before the first inventory event reaches this tab.
    if (!active) void client.invalidateQueries({ queryKey: libraryKeys.all });
  }, [active, client, job.id]);

  const summary = [];
  if (job.result !== 'succeeded') summary.push(runStatusLabel(t, job));
  if (active) {
    summary.push(t('detail.processedSoFar', { count: processedCount(job) }));
  } else {
    summary.push(progressLabel(t, job, false));
    const reasons = Object.entries(counts ?? {}).sort(([, a], [, b]) => b - a);
    for (const [code, count] of reasons.slice(0, 2)) {
      const reason = code === 'tag_no_data' ? t('outcome.noData') : reasonLabel(t, code);
      summary.push(t('fileOrganization.reasonCount', { reason, value: format.number(count) }));
    }
  }

  return (
    <Group className={classes.fillResult} gap="xs" wrap="nowrap" mt="xs" p="xs">
      {active && <JobStream jobId={job.id} />}
      {active && <Loader size="xs" />}
      <Text size="sm" role="status" flex={1}>{summary.join(' · ')}</Text>
      <Anchor component={Link} to={`/jobs/${encodeURIComponent(job.id)}`} size="sm" fw={500}>
        {t('tagging.viewResults')}
      </Anchor>
      {!active && <CloseButton size="sm" aria-label={t('inspector.close')} onClick={onDismiss} />}
    </Group>
  );
}
