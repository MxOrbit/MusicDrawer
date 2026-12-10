import { Alert, Button, Group, Loader, SegmentedControl, Stack, Text, Title } from '@mantine/core';
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import { useQueryParam } from '../../app/useQueryParam';
import classes from './Duplicates.module.css';
import { DuplicateGroupCard } from './DuplicateGroupCard';
import { MATCH_FILTERS, parseMatchFilter } from './groups';
import { useDuplicateGroups, useRefreshJobOnNewDeletions } from './queries';

export function DuplicatesPanel({ job }: { job: Job }) {
  const { t } = useTranslation();
  const [filterParam, setFilterParam] = useQueryParam('match');
  const includesWeak = job.duplicates?.include_weak === true;
  const filter = includesWeak ? parseMatchFilter(filterParam) : 'all';
  const finished = job.status === 'completed';
  const groups = useDuplicateGroups(job.id, filter, finished);
  const loaded = useMemo(() => (groups.data?.pages ?? []).flat(), [groups.data]);
  useRefreshJobOnNewDeletions(job.id, filter, loaded);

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
              aria-labelledby="duplicates-filter-label"
              value={filter}
              onChange={(value) => setFilterParam(value === 'all' ? null : value, { replace: true })}
              data={MATCH_FILTERS.map((option) => ({ value: option, label: t(`duplicates.filter.${option}`) }))}
            />
          </Stack>
        ) : null}
      </Group>

      {!finished ? (
        <Text c="dimmed" size="sm" role="status">
          {job.status === 'failed' ? t('duplicates.scanFailed') : t('duplicates.scanRunning')}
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
          <Stack gap="md" role="list" aria-label={t('duplicates.list')}>
            {loaded.map((group) => (
              <div key={group.id} role="listitem">
                <DuplicateGroupCard job={job} group={group} filter={filter} />
              </div>
            ))}
          </Stack>
          {groups.hasNextPage ? (
            <Group justify="center">
              <Button variant="default" loading={groups.isFetchingNextPage} onClick={() => void groups.fetchNextPage()}>
                {groups.isFetchingNextPage ? t('duplicates.loadingMore') : t('duplicates.loadMore')}
              </Button>
            </Group>
          ) : null}
        </Stack>
      )}
    </section>
  );
}
