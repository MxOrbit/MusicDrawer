import { Alert, Button, Group, Pagination, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import { errorLabel } from '../jobs/labels';

export function PageControls({ page, total, pageSize, label, onChange }: {
  page: number;
  total: number;
  pageSize: number;
  label: string;
  onChange: (page: number) => void;
}) {
  const { t } = useTranslation();
  const start = (page - 1) * pageSize + 1;
  return (
    <Group gap="xs" justify="space-between">
      <Text size="sm" c="dimmed" aria-live="polite">{total > 0
        ? t('cleanup.range', { start, end: Math.min(start + pageSize - 1, total), total })
        : t('cleanup.matchCount', { total })}</Text>
      {total > pageSize ? (
        <Pagination
          size="xs"
          gap={4}
          total={Math.ceil(total / pageSize)}
          value={page}
          onChange={onChange}
          siblings={0}
          role="navigation"
          aria-label={label}
          getControlProps={(control) => ({ 'aria-label': t(`cleanup.pagination.${control}`) })}
          getItemProps={(pageNumber) => ({ 'aria-label': t('cleanup.pageNumber', { number: pageNumber }) })}
        />
      ) : null}
    </Group>
  );
}

export function QueryError({ error, retry }: { error: Error; retry: () => void }) {
  const { t } = useTranslation();
  return <Alert color="red" role="alert">
    <Group gap="xs" justify="space-between">
      <Text size="sm">{error instanceof ApiError ? errorLabel(t, error) : t('detail.loadFailed')}</Text>
      <Button size="compact-sm" variant="default" onClick={retry}>{t('detail.retry')}</Button>
    </Group>
  </Alert>;
}
