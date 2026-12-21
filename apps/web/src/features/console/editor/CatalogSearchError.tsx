import { Alert, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../../api/errors';
import { catalogName } from '../../tagging/catalogs';
import { editorErrorKey } from './errors';
import type { Catalog } from './types';

export function CatalogSearchError({ error, source }: { error: unknown; source: Catalog | 'lrclib' }) {
  const { t, i18n } = useTranslation();
  const retryAt = error instanceof ApiError ? error.retryAt : undefined;
  return (
    <Alert color="orange" role="alert" p="xs" title={source === 'lrclib' ? 'LRCLIB' : catalogName(t, source)}>
      <Text size="sm">{t(editorErrorKey(error))}</Text>
      {retryAt !== undefined && (
        <Text size="sm">{t('releaseMatch.retryAt', {
          time: new Date(retryAt).toLocaleTimeString(i18n.language),
        })}</Text>
      )}
      {source !== 'lrclib' && <Text size="sm">{t('releaseMatch.switchSource')}</Text>}
    </Alert>
  );
}
