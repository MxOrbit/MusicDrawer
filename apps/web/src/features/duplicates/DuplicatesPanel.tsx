import { Alert, Button, Checkbox, Group, Loader, SegmentedControl, Stack, Text, Title } from '@mantine/core';
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { isJobActive, isJobInterrupted, type Job } from '../../api/types';
import { useQueryParam } from '../../app/useQueryParam';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import classes from './Duplicates.module.css';
import { DuplicateGroupCard } from './DuplicateGroupCard';
import { isUnresolvedTimeout, MATCH_FILTERS, parseMatchFilter } from './groups';
import { useDuplicateGroups, useRefreshJobOnNewDeletions } from './queries';

export function DuplicatesPanel({ job, unavailableFingerprints }: { job: Job; unavailableFingerprints: number }) {
  const { t } = useTranslation();
  const [filterParam, setFilterParam] = useQueryParam('match');
  const [timeoutParam, setTimeoutParam] = useQueryParam('timed_out');
  const timedOut = timeoutParam === 'true';
  const includesWeak = job.duplicates?.include_weak === true;
  const filter = includesWeak ? parseMatchFilter(filterParam) : 'all';
  const interrupted = isJobInterrupted(job);
  const finished = !interrupted && (job.result === 'succeeded' || job.result === 'partially_failed');
  const groups = useDuplicateGroups(job.id, filter, timedOut, finished);
  const loaded = useMemo(() => {
    const all = (groups.data?.pages ?? []).flat();
    return timedOut ? all.filter(isUnresolvedTimeout) : all;
  }, [groups.data, timedOut]);
  useRefreshJobOnNewDeletions(job.id, filter, timedOut, loaded);

  return (
    <section aria-labelledby="duplicates-heading" className={classes.panel}>
      <Group justify="space-between" align="flex-end" wrap="wrap" mb="sm">
        <Title order={3} size="h5" id="duplicates-heading">
          {t('duplicates.heading')}
        </Title>
        {includesWeak ? (
          <Stack gap={4}>
            <Text size="sm" fw={500} id="duplicates-filter-label">
              {t('duplicates.filter.label')}
            </Text>
            <SegmentedControl
              className={classes.matchFilter}
              aria-labelledby="duplicates-filter-label"
              value={filter}
              onChange={(value) => setFilterParam(value === 'all' ? null : value, { replace: true })}
              data={MATCH_FILTERS.map((option) => ({ value: option, label: t(`duplicates.filter.${option}`) }))}
            />
          </Stack>
        ) : null}
      </Group>
      {unavailableFingerprints > 0 ? (
        <Alert color="yellow" mb="sm" role="status">
          {t('duplicates.fingerprintFallback', { count: unavailableFingerprints })}
        </Alert>
      ) : null}
      {finished ? (
        <Stack gap="xs" mb="sm">
          <Text size="sm" c="dimmed">{t(includesWeak ? 'duplicates.directMatches' : 'duplicates.directStrictMatches')}</Text>
          <Checkbox
            size="xs"
            label={t('reasons.file_busy_timeout')}
            checked={timedOut}
            onChange={(event) => setTimeoutParam(event.currentTarget.checked ? 'true' : null, { replace: true })}
          />
        </Stack>
      ) : null}

      {!finished ? (
        <Text c="dimmed" size="sm" role="status">
          {t(isJobActive(job) ? 'duplicates.scanRunning' : job.result === 'failed' && !interrupted ? 'duplicates.scanFailed' : 'duplicates.scanIncomplete')}
        </Text>
      ) : groups.isPending ? (
        <Group justify="center" p="xl">
          <Loader size="sm" />
        </Group>
      ) : groups.isError ? (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('duplicates.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void groups.refetch()}>
              {t('duplicates.retry')}
            </Button>
          </Group>
        </Alert>
      ) : loaded.length === 0 ? (
        <Text c="dimmed" size="sm">
          {t('duplicates.empty')}
        </Text>
      ) : (
        <Stack gap="md">
          <AutomaticDecisionNotice recommendations />
          <Stack gap="md" role="list" aria-label={t('duplicates.list')}>
            {loaded.map((group) => (
              <div key={group.id} role="listitem">
                <DuplicateGroupCard job={job} group={group} filter={filter} />
              </div>
            ))}
          </Stack>
          {groups.hasNextPage ? (
            <Group justify="center">
              <Button variant="default" loading={groups.isFetchingNextPage} disabled={groups.isRefetching} onClick={() => void groups.fetchNextPage()}>
                {groups.isFetchingNextPage ? t('duplicates.loadingMore') : t('duplicates.loadMore')}
              </Button>
            </Group>
          ) : null}
        </Stack>
      )}
    </section>
  );
}
