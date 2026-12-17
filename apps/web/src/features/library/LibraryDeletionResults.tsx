import { Loader, Stack, Text, Title } from '@mantine/core';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, type Job } from '../../api/types';
import { CleanupItemResult } from '../cleanup/CleanupItemResult';
import { PageControls, QueryError } from '../cleanup/CleanupPaging';
import { jobKeys } from '../jobs/queries';
import classes from '../cleanup/Cleanup.module.css';

const PAGE_SIZE = 50;

export function LibraryDeletionResults({ job }: { job: Job }) {
  const { t } = useTranslation();
  const api = useApi();
  const client = useQueryClient();
  const [page, setPage] = useState(1);
  const active = isJobActive(job);
  const marker = `${job.state}/${job.result}/${job.revision}`;
  const seen = useRef(marker);
  const items = useQuery({
    queryKey: [...jobKeys.allItems(job.id), 'library-deletion', page],
    queryFn: ({ signal }) => api.listLibraryDeletionItems(job.id, { offset: (page - 1) * PAGE_SIZE, limit: PAGE_SIZE }, signal),
    refetchInterval: active ? 3_000 : false,
    retry: false,
  });
  useEffect(() => {
    if (seen.current !== marker) {
      seen.current = marker;
      void client.invalidateQueries({ queryKey: jobKeys.allItems(job.id) });
    }
  }, [client, job.id, marker]);

  return (
    <Stack component="section" gap="xs" aria-label={t('libraryDeletion.results')}>
      <Title order={3} size="h5">{t('libraryDeletion.results')}</Title>
      {items.isPending ? (
        <Loader size="sm" role="status" aria-label={t('detail.loading')} />
      ) : items.isError ? (
        <QueryError error={items.error} retry={() => void items.refetch()} />
      ) : (
        <>
          <PageControls page={page} total={items.data.total} pageSize={PAGE_SIZE} label={t('libraryDeletion.results')} onChange={setPage} />
          <ul className={classes.operationItems}>
            {items.data.items.map(({ path, result, target }) => (
              <li key={`${target.candidate_id}/${target.member_id ?? ''}`}>
                <Text size="sm" ff="monospace"><bdi>{path || t('directoryPicker.root')}</bdi></Text>
                {result ? <CleanupItemResult result={result} path={path} libraryDeletion /> : (
                  <Text size="xs" c="dimmed">{t(active ? 'cleanup.status.pending' : 'cleanup.itemNotProcessed')}</Text>
                )}
              </li>
            ))}
          </ul>
        </>
      )}
    </Stack>
  );
}
