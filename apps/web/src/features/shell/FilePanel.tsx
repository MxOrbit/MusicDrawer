import { Alert, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { IconCopy, IconFileOff, IconFileText, IconMusic, IconTrash } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { ViewerFile } from '../../api/client';
import { ApiError } from '../../api/errors';
import type { FileResult, JobKind } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { RunZone } from '../files/FileRow';
import { FileDiagnostics } from '../jobs/FileDiagnostics';
import { isAttachmentRecoveryResult } from '../jobs/labels';
import { rowPath, rowState, type ListRow } from '../files/model';
import { splitFilePath } from '../library/paths';
import { PlayerControls } from '../player/PlayerControls';
import { ScanFileControl } from '../scanFile/ScanFileControl';
import { canRescanResult } from '../scanFile/conflict';
import { useShell } from './ShellContext';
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

/**
 * What this run recorded and why, ahead of anything about the file itself, so a failure to open the file hides neither.
 * A result that stopped on a conflict with the file also offers to read the file again, at `scanPath`.
 */
function RunBlock({ jobId, row, result, jobKind, scanPath }: { jobId?: string; row: ListRow; result: FileResult; jobKind: JobKind | null; scanPath: string }) {
  return (
    <Stack gap="sm">
      <RunZone result={result} kind={jobKind ?? 'scan'} block showOutputs={jobId === undefined || jobKind !== 'archive_music'} />
      {jobId === undefined ? null : <FileDiagnostics jobId={jobId} rowKey={row.key} result={result} jobKind={jobKind} />}
      {jobId !== undefined && canRescanResult(result) && scanPath !== '' ? (
        <ScanFileControl key={row.key} path={scanPath} openKnown={row.fileId === null && result.reason === 'file_busy_timeout'} />
      ) : null}
    </Stack>
  );
}

/** A run record keeps what the job saw. It offers nothing that needs the file itself. */
export function RecordPanel({ jobId, row, jobKind, onClose }: { jobId?: string; row: ListRow; jobKind: JobKind | null; onClose: () => void }) {
  const { t } = useTranslation();
  const path = rowPath(row);
  const state = rowState(row);
  const attachment = state === 'unidentified' && isAttachmentRecoveryResult(row.result);
  return (
    <div className={classes.content}>
      <div className={classes.body}>
        <Stack gap="md">
          {row.result !== null ? <RunBlock jobId={jobId} row={row} result={row.result} jobKind={jobKind} scanPath={path} /> : null}
          <Group gap="xs">
            {attachment ? <IconFileText size={18} aria-hidden /> : <IconFileOff size={18} aria-hidden />}
            <Text fw={600} dir="auto">{splitFilePath(path).name}</Text>
          </Group>
          <CopyPath path={path} />
          {attachment ? null : <div className={classes.notice}>
            {state === 'replaced' ? t('inspector.replacedNotice') : state === 'deleted' ? t('inspector.deletedNotice') : t('inspector.unidentifiedNotice')}
          </div>}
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
  /** The job whose results the row belongs to. Without it the panel has no run to explain. */
  jobId?: string;
  row?: ListRow;
  jobKind: JobKind | null;
  /** The editor form for this file, rendered below the file's details. */
  editor: ReactNode;
}

/** Cover, playback and path of one file, then this run's result and the tag form. */
export function FilePanel({ fileId, jobId, row, jobKind, editor }: FilePanelProps) {
  const { t } = useTranslation();
  const api = useApi();
  const { previewLibraryDeletion } = useShell();
  const query = useQuery({
    queryKey: ['viewer', fileId],
    queryFn: ({ signal }) => api.getViewerFile(fileId, signal),
    retry: false,
    refetchOnWindowFocus: false,
  });

  // The path of the file the viewer opened, or else the path the row recorded.
  const scanPath = query.data?.path ?? (row === undefined ? '' : rowPath(row));

  return (
    <div className={classes.content}>
      <div className={classes.body}>
        <Stack gap="lg">
          {row?.result ? <RunBlock jobId={jobId} row={row} result={row.result} jobKind={jobKind} scanPath={scanPath} /> : null}
          {query.isPending ? (
            <Group justify="center" p="md" role="status" aria-label={t('viewer.loading')}><Loader size="sm" /></Group>
          ) : query.isError ? (
            <ViewerFailure error={query.error} onRetry={() => void query.refetch()} />
          ) : (
            <Stack gap="xs" align="start">
              <FileHeader file={query.data} unreadable={row?.current?.availability === 'unreadable'} />
              <Button
                size="compact-sm"
                variant="default"
                leftSection={<IconTrash size={14} aria-hidden />}
                aria-haspopup="dialog"
                onClick={(event) => previewLibraryDeletion({ kind: 'tracks', ids: [fileId] }, event.currentTarget)}
              >{t('libraryDeletion.preview')}</Button>
            </Stack>
          )}
          {editor}
        </Stack>
      </div>
    </div>
  );
}

/** Says why the viewer could not open the file. A file that is gone is not helped by reading it again, so it has no Retry. A changed file (409) names its cause and keeps Retry. */
function ViewerFailure({ error, onRetry }: { error: Error; onRetry: () => void }) {
  const { t } = useTranslation();
  const status = error instanceof ApiError ? error.status : null;
  if (status === 404) {
    return <Alert color="yellow" role="alert"><Text size="sm">{t('viewer.unavailable')}</Text></Alert>;
  }
  return (
    <Alert color="red" role="alert">
      <Group justify="space-between">
        <Text size="sm">{status === 409 ? t('viewer.changed') : t('viewer.loadFailed')}</Text>
        <Button size="compact-sm" variant="default" onClick={onRetry}>{t('files.retry')}</Button>
      </Group>
    </Alert>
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
