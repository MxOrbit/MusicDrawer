import { Alert, Button, Checkbox, Group, Loader, SegmentedControl, Stack, Text, Title } from '@mantine/core';
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { isJobActive, isJobInterrupted, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { useQueryParam } from '../../app/useQueryParam';
import { jobScopeLabel } from '../jobs/labels';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import classes from './Duplicates.module.css';
import { DuplicateGroupCard } from './DuplicateGroupCard';
import { isUnresolvedTimeout, MATCH_FILTERS, parseMatchFilter } from './groups';
import { useDuplicateGroups, useRefreshJobOnNewDeletions } from './queries';

export function DuplicatesPanel({ job, unavailableFingerprints }: { job: Job; unavailableFingerprints: number }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const [filterParam, setFilterParam] = useQueryParam('match');
  const [timeoutParam, setTimeoutParam] = useQueryParam('timed_out');
  const timedOut = timeoutParam === 'true';
  const includesWeak = job.duplicates?.include_weak === true;
  const filter = includesWeak ? parseMatchFilter(filterParam) : 'all';
  const interrupted = isJobInterrupted(job);
  const finished = job.state === 'finished' && !interrupted && (job.result === 'succeeded' || job.result === 'partially_failed');
  const groups = useDuplicateGroups(job.id, filter, timedOut, finished);
  const loaded = useMemo(() => {
    const all = (groups.data?.pages ?? []).flat();
    return timedOut ? all.filter(isUnresolvedTimeout) : all;
  }, [groups.data, timedOut]);
  useRefreshJobOnNewDeletions(job.id, filter, timedOut, loaded);

  const filtered = filter !== 'all' || timedOut;
  const showTimeout = timedOut || groups.hasNextPage || loaded.some(isUnresolvedTimeout);
  const summary = [
    jobScopeLabel(t, job),
    t('runSummary.read', { value: format.number(job.unchanged + job.updated) }),
    filter !== 'all' ? t(`duplicates.filter.${filter}`) : t(includesWeak ? 'runSummary.both' : 'duplicates.filter.strict'),
  ];
  if (finished && !filtered && job.duplicate_group_count != null) {
    summary.push(t('runSummary.groups', { value: format.number(job.duplicate_group_count) }));
  } else if (finished && groups.isSuccess) {
    summary.push(t(groups.hasNextPage ? 'runSummary.atLeast' : 'runSummary.groups', { value: format.number(loaded.length) }));
  }

  return (
    <section aria-labelledby="duplicates-heading" className={classes.panel}>
      <Group justify="space-between" align="flex-end" wrap="wrap" mb="sm">
        <div>
          <Title order={3} size="h5" id="duplicates-heading">
            {t('duplicates.heading')}
          </Title>
          <Text size="sm" fw={500} mt={4} aria-live="polite">{summary.join(' · ')}</Text>
        </div>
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
          {showTimeout ? (
            <Checkbox
              size="xs"
              label={t('reasons.file_busy_timeout')}
              checked={timedOut}
              onChange={(event) => setTimeoutParam(event.currentTarget.checked ? 'true' : null, { replace: true })}
            />
          ) : null}
        </Stack>
      ) : null}

      {job.state === 'cancelled' ? null : !finished ? (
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
      ) : loaded.length === 0 && filtered ? (
        <Text c="dimmed" size="sm">
          {t('duplicates.empty')}
        </Text>
      ) : loaded.length === 0 ? null : (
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
