import { Alert, Badge, Group, Loader, Stack, Text } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { CleanupCandidate, CleanupEntry, CleanupPreview } from '../../api/cleanup';
import { ApiError } from '../../api/errors';
import { useFormatters } from '../../i18n/format';
import { errorLabel } from '../jobs/labels';
import { CleanupItemResult } from './CleanupItemResult';
import { CleanupFindings } from './CleanupRow';
import classes from './Cleanup.module.css';
import { MotionModal as Modal } from '../../app/MotionModal';

export interface PreviewTarget {
  candidate: CleanupCandidate;
  entry: CleanupEntry;
  memberId?: string;
}

// The response carries image bytes. Preview never navigates to or fetches a path.
const IMAGE_TYPES = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/bmp', 'image/x-icon', 'image/vnd.microsoft.icon', 'image/avif']);

function CoverPreview({ mime, data, path }: { mime: string; data: string; path: string }) {
  const { t } = useTranslation();
  const [failed, setFailed] = useState(false);
  return IMAGE_TYPES.has(mime) && !failed ? (
    <div className={classes.coverFrame}>
      <img className={classes.cover} src={`data:${mime};base64,${data}`} alt={t('cleanup.coverFor', { path })} onError={() => setFailed(true)} />
    </div>
  ) : <Alert color="yellow">{t('errors.cleanup_preview_unavailable')}</Alert>;
}

function PreviewContents({ preview, path }: { preview: CleanupPreview; path: string }) {
  const { t } = useTranslation();
  switch (preview.kind) {
    case 'lyrics':
      return <pre className={classes.lyrics} tabIndex={0} aria-label={t('cleanup.lyricPreview')}>{preview.text || t('cleanup.emptyPreview')}</pre>;
    case 'cover':
      return <CoverPreview mime={preview.mime} data={preview.data} path={path} />;
    case 'symlink': {
      const link = preview.link;
      return (
        <Stack gap="xs">
          <dl className={classes.facts}>
            <dt>{t('cleanup.rawTarget')}</dt><dd><code><bdi>{link.raw_target}</bdi></code></dd>
            <dt>{t('cleanup.resolvedTarget')}</dt><dd><code><bdi>{link.resolved_target}</bdi></code></dd>
            <dt>{t('cleanup.linkOwnership')}</dt><dd>{t(link.managed ? 'cleanup.managedLink' : 'cleanup.unmanagedLink')}</dd>
          </dl>
          <Text size="sm">{preview.finding ? t(`cleanup.finding.${preview.finding}`) : t('cleanup.linkResolves')}</Text>
          {link.detail ? <Text size="sm" c="dimmed">{link.detail}</Text> : null}
        </Stack>
      );
    }
    case 'embedded_lyrics':
      return 'text' in preview && typeof preview.text === 'string' ? (
        <pre className={classes.lyrics} tabIndex={0} aria-label={t('cleanup.lyricPreview')}>{preview.text || t('cleanup.emptyPreview')}</pre>
      ) : <Text size="sm">{t('cleanup.embeddedPreview')}</Text>;
  }
}

function LivePreview({ jobId, target }: { jobId: string; target: PreviewTarget }) {
  const { t } = useTranslation();
  const api = useApi();
  const preview = useQuery({
    queryKey: ['cleanup-preview', jobId, target.candidate.id, target.memberId],
    queryFn: ({ signal }) => api.getCleanupPreview(jobId, target.candidate.id, target.memberId, signal),
    gcTime: 0,
    staleTime: 0,
    refetchOnMount: 'always',
    refetchOnWindowFocus: false,
    retry: false,
  });

  if (preview.isPending || preview.isFetching) {
    return <Group justify="center" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group>;
  }
  if (preview.isError) {
    return (
      <Alert color="yellow" role="status">
        {preview.error instanceof ApiError ? errorLabel(t, preview.error) : t('errors.cleanup_preview_unavailable')}
      </Alert>
    );
  }
  return <PreviewContents preview={preview.data} path={target.entry.path} />;
}

export function CleanupPreviewDialog({ jobId, target, onClose }: { jobId: string; target: PreviewTarget | null; onClose: () => void }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const fullScreen = useMediaQuery('(max-width: 36em)');
  const entry = target?.entry;

  return (
    <Modal opened={target !== null} onClose={onClose} fullScreen={fullScreen} size="lg" title={t('cleanup.entryDetails')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}>
      {target && entry ? (
        <Stack gap="sm">
          <div className={classes.detailPath}><code><bdi>{entry.path || t('directoryPicker.root')}</bdi></code></div>
          <dl className={classes.facts}>
            <dt>{t('cleanup.type')}</dt><dd>{t(`cleanup.kind.${entry.kind}`)}</dd>
            <dt>{t('cleanup.size')}</dt><dd>{entry.bytes == null ? t('cleanup.unknownSize') : format.fileSize(entry.bytes)}</dd>
            {entry.modified_at == null ? null : <><dt>{t('cleanup.modified')}</dt><dd>{format.dateTime(entry.modified_at)}</dd></>}
          </dl>
          {target.memberId === undefined && target.candidate.categories.length > 0 ? (
            <Group gap="xs">{target.candidate.categories.map((category) => (
              <Badge key={category} color="gray" variant="outline" size="sm" className={classes.badge}>{t(`cleanup.category.${category}`)}</Badge>
            ))}</Group>
          ) : null}
          {target.memberId === undefined ? <CleanupFindings findings={target.candidate.findings} /> : null}
          {entry.result ? <CleanupItemResult result={entry.result} path={entry.path} /> : null}
          {entry.preview ? <LivePreview jobId={jobId} target={target} /> : null}
        </Stack>
      ) : null}
    </Modal>
  );
}
