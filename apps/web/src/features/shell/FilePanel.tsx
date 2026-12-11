import { Alert, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { IconCopy, IconFileOff, IconMusic } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { ViewerFile } from '../../api/client';
import { ApiError } from '../../api/errors';
import type { JobKind } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { RunZone } from '../files/FileRow';
import { rowPath, rowState, type ListRow } from '../files/model';
import { splitFilePath } from '../library/paths';
import { PlayerControls } from '../player/PlayerControls';
import classes from './Inspector.module.css';

export function filePanelTitle(row: ListRow | undefined, fallback: string): string {
  if (row === undefined) return fallback;
  return row.current?.media?.title || splitFilePath(rowPath(row)).name;
}

function CopyPath({ path }: { path: string }) {
  const { t } = useTranslation();
  const [copied, setCopied] = useState<'copied' | 'failed' | null>(null);
  return (
    <>
      <div className={classes.pathLine}>
        <span dir="auto" style={{ flex: 1 }}>{path}</span>
        <Button
          size="compact-xs"
          variant="subtle"
          color="gray"
          leftSection={<IconCopy size={12} aria-hidden />}
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(path);
              setCopied('copied');
            } catch {
              setCopied('failed');
            }
          }}
        >
          {t('viewer.copy')}
        </Button>
      </div>
      {copied === null ? null : <Text size="xs" c="dimmed" role="status">{copied === 'copied' ? t('viewer.copied') : t('viewer.copyManually')}</Text>}
    </>
  );
}

/** A run record keeps what the job saw. It offers nothing that needs the file itself. */
export function RecordPanel({ row, jobKind, onClose }: { row: ListRow; jobKind: JobKind | null; onClose: () => void }) {
  const { t } = useTranslation();
  const path = rowPath(row);
  const state = rowState(row);
  return (
    <div className={classes.content}>
      <div className={classes.body}>
        <Stack gap="md">
          {row.result !== null ? <RunZone result={row.result} kind={jobKind ?? 'scan'} block /> : null}
          <Group gap="xs">
            <IconFileOff size={18} aria-hidden />
            <Text fw={600} dir="auto">{splitFilePath(path).name}</Text>
          </Group>
          <CopyPath path={path} />
          <div className={classes.notice}>
            {state === 'replaced' ? t('inspector.replacedNotice') : state === 'deleted' ? t('inspector.deletedNotice') : t('inspector.unidentifiedNotice')}
          </div>
        </Stack>
      </div>
      <div className={classes.footer}>
        <Button variant="default" onClick={onClose}>{t('inspector.close')}</Button>
      </div>
    </div>
  );
}

interface FilePanelProps {
  fileId: string;
  row?: ListRow;
  jobKind: JobKind | null;
  /** The editor form for this file, rendered below the file's details. */
  editor: ReactNode;
}

/** Cover, playback and path of one file, then this run's result and the tag form. */
export function FilePanel({ fileId, row, jobKind, editor }: FilePanelProps) {
  const { t } = useTranslation();
  const api = useApi();
  const query = useQuery({
    queryKey: ['viewer', fileId],
    queryFn: ({ signal }) => api.getViewerFile(fileId, signal),
    retry: false,
    refetchOnWindowFocus: false,
  });

  return (
    <div className={classes.content}>
      <div className={classes.body}>
        <Stack gap="lg">
          {query.isPending ? (
            <Group justify="center" p="md" role="status" aria-label={t('viewer.loading')}><Loader size="sm" /></Group>
          ) : query.isError ? (
            <Alert color="red" role="alert">
              <Group justify="space-between">
                <Text size="sm">{query.error instanceof ApiError && query.error.status === 404 ? t('viewer.unavailable') : t('viewer.loadFailed')}</Text>
                <Button size="compact-sm" variant="default" onClick={() => void query.refetch()}>{t('files.retry')}</Button>
              </Group>
            </Alert>
          ) : (
            <FileHeader file={query.data} unreadable={row?.current?.availability === 'unreadable'} />
          )}
          {row?.result ? <RunZone result={row.result} kind={jobKind ?? 'scan'} block /> : null}
          {editor}
        </Stack>
      </div>
    </div>
  );
}

function FileHeader({ file, unreadable }: { file: ViewerFile; unreadable: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const api = useApi();
  const [coverFailed, setCoverFailed] = useState(false);
  const name = splitFilePath(file.path).name;
  const quality = [
    file.format,
    file.duration_ms == null ? null : format.duration(file.duration_ms),
    format.fileSize(file.size),
    file.bitrate_kbps == null ? null : t('duplicates.kbps', { value: format.number(file.bitrate_kbps) }),
    file.sample_rate == null ? null : t('duplicates.hertz', { value: format.number(file.sample_rate) }),
  ].filter((part): part is string => part !== null);

  const hasCover = file.media.has_cover && !coverFailed;
  return (
    <Stack gap="sm">
      {unreadable ? <Alert color="yellow" p="xs">{t('fileList.cantReadHint')}</Alert> : null}
      <div className={classes.fileHead}>
        {hasCover ? (
          <img
            className={classes.cover}
            src={api.viewerCoverUrl(file.file_id, file.revision)}
            alt={t('refinement.coverOf', { name })}
            onError={() => setCoverFailed(true)}
          />
        ) : (
          <div className={classes.coverPlaceholder} title={t('refinement.noCover')}>
            <IconMusic size={22} aria-hidden />
            <span className="visually-hidden">{t('refinement.noCover')}</span>
          </div>
        )}
        <div className={classes.fileHeadText}>
          <PlayerControls track={{ fileId: file.file_id, revision: file.revision, name }} />
          <CopyPath path={file.path} />
          <Text size="xs" c="dimmed">{quality.join(' · ')}</Text>
        </div>
      </div>
    </Stack>
  );
}
