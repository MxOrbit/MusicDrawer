import { Alert, Button, Checkbox, Stack, Text } from '@mantine/core';
import { useMutation, useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { components } from '../../api/schema';
import classes from './FileDiagnostics.module.css';

type Review = components['schemas']['ArchiveReview'];

export function ArchiveReview({ jobId, rowId }: { jobId: string; rowId: string }) {
  const { t } = useTranslation();
  const api = useApi();
  const [checked, setChecked] = useState<string | null>(null);
  const review = useQuery({
    queryKey: ['jobs', jobId, 'archive-review', rowId],
    queryFn: ({ signal }) => api.inspectArchive(jobId, rowId, signal),
    gcTime: 0,
    retry: false,
  });
  const confirm = useMutation({
    mutationFn: (snapshot: Review) => api.confirmArchive(jobId, rowId, snapshot),
    onError: () => setChecked(null),
    retry: false,
  });

  if (confirm.isSuccess) return <Text role="status" size="sm">{t('diagnostics.archiveClosed')}</Text>;
  if (review.isError || confirm.isError) {
    return (
      <Alert color="orange">
        <Text size="sm">{t('cleanup.reviewFailed')}</Text>
        <Button size="compact-sm" variant="default" onClick={() => {
          confirm.reset();
          setChecked(null);
          void review.refetch();
        }}>{t('cleanup.reviewRefresh')}</Button>
      </Alert>
    );
  }
  const snapshot = review.data;
  if (!snapshot) return null;
  return (
    <Stack gap="xs">
      <Text size="sm">{t('diagnostics.archiveReview')}</Text>
      <ul className={classes.message}>
        {snapshot.tracks.map((path, index) => <li key={index}><bdi translate="no">{path}</bdi></li>)}
      </ul>
      <Checkbox
        label={t('diagnostics.tracksChecked')}
        checked={checked === snapshot.revision}
        disabled={confirm.isPending}
        onChange={event => setChecked(event.currentTarget.checked ? snapshot.revision : null)}
      />
      <Button size="compact-sm" variant="light" loading={confirm.isPending}
        disabled={checked !== snapshot.revision || review.isFetching}
        onClick={() => confirm.mutate(snapshot)}>
        {t('diagnostics.closeArchive')}
      </Button>
    </Stack>
  );
}
