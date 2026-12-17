import { Link } from 'react-router';
import { Alert, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import { errorLabel, reasonLabel } from '../jobs/labels';
import classes from './Duplicates.module.css';
import { reloadGroups, useDeleteDuplicates, useDeletionPreview } from './queries';
import { MotionModal as Modal } from '../../app/MotionModal';

interface DeleteDuplicatesModalProps {
  jobId: string;
  groupId: string;
  /** The audio files chosen for deletion, or null while the dialog is closed. */
  paths: string[] | null;
  onClose: () => void;
}

function PathList({ label, paths }: { label: string; paths: string[] }) {
  return (
    <Stack gap={4}>
      <Text size="sm" fw={600}>
        {label}
      </Text>
      <ul className={classes.pathList} aria-label={label} tabIndex={0}>
        {paths.map((path) => (
          <li key={path} dir="auto">
            {path}
          </li>
        ))}
      </ul>
    </Stack>
  );
}

export function DeleteDuplicatesModal({ jobId, groupId, paths, onClose }: DeleteDuplicatesModalProps) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const preview = useDeletionPreview(jobId, groupId, paths);
  const deletion = useDeleteDuplicates(jobId, groupId);

  const conflict = deletion.error instanceof ApiError && deletion.error.code === 'duplicate_conflict';
  const cancelled = deletion.error instanceof ApiError && deletion.error.code === 'duplicate_cancelled';
  const timedOut = deletion.error instanceof ApiError && deletion.error.status === 409 && deletion.error.code === 'file_busy_timeout';
  const failure = deletion.error ?? preview.error;
  const failureDetail = failure instanceof ApiError
    ? failure.code === 'file_busy_timeout' ? reasonLabel(t, failure.code) : errorLabel(t, failure)
    : null;
  const fileCount = preview.data === undefined ? 0 : preview.data.audio.length + preview.data.lyrics.length;

  function close() {
    deletion.reset();
    onClose();
  }

  function reviewAgain() {
    deletion.reset();
    void reloadGroups(queryClient, jobId);
    void preview.refetch();
  }

  function confirm() {
    if (paths === null || preview.data === undefined || fileCount === 0 || preview.isFetching) {
      return;
    }
    deletion.mutate(
      { paths, token: preview.data.token },
      {
        onSuccess: close,
        onError: (error) => {
          // A stale token leaves the group open. A changed file closes the group, and the card then shows it as closed.
          if (error instanceof ApiError && error.code === 'duplicate_conflict') {
            void reloadGroups(queryClient, jobId);
          }
        },
      },
    );
  }

  return (
    <Modal
      opened={paths !== null}
      onClose={close}
      title={t('duplicates.delete.title')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="xl"
      centered
    >
      {paths === null ? null : (
        <Stack gap="md">
          {preview.isPending ? (
            <Group justify="center" p="md" role="status" aria-label={t('duplicates.delete.loading')}>
              <Loader size="sm" />
            </Group>
          ) : null}

          {preview.data === undefined ? null : (
            <>
              <div>
                <Text size="sm">
                  {t('duplicates.delete.summary', { audio: preview.data.audio.length, lyrics: preview.data.lyrics.length })}
                </Text>
                <Text size="sm">{t('musicArchive.affectedLinkCount', { count: preview.data.affected_links.length })}</Text>
              </div>
              <PathList label={t('duplicates.delete.audioFiles')} paths={preview.data.audio} />
              {preview.data.lyrics.length === 0 ? null : (
                <PathList label={t('duplicates.delete.lyricsFiles')} paths={preview.data.lyrics} />
              )}
              {preview.data.affected_links.length === 0 ? null : (
                <Alert color="yellow" title={t('duplicates.delete.linksTitle')}>
                  <ul className={classes.pathList} aria-label={t('duplicates.delete.linksTitle')} tabIndex={0}>
                    {preview.data.affected_links.map((link) => (
                      <li key={link} dir="auto">
                        {link}
                      </li>
                    ))}
                  </ul>
                </Alert>
              )}
              <Text size="sm" c="dimmed">
                {t('duplicates.delete.permanent')}
              </Text>
            </>
          )}

          {failure === null ? null : (
            <Alert color="red" role="alert">
              <Group justify="space-between" wrap="nowrap" align="flex-start">
                <Text size="sm">
                  {cancelled ? t('errors.duplicate_cancelled') : conflict
                    ? t('duplicates.delete.conflict')
                    : failureDetail === null
                      ? t('duplicates.delete.failed')
                      : t('duplicates.delete.failedWithDetail', { detail: failureDetail })}
                </Text>
                {conflict || preview.isError || cancelled || timedOut ? (
                  <Button size="compact-sm" variant="default" onClick={reviewAgain}>
                    {t('duplicates.delete.reviewAgain')}
                  </Button>
                ) : null}
              </Group>
            </Alert>
          )}

          {deletion.isPending ? (
            <Group justify="space-between">
              <Text size="sm" role="status">{t('queue.deletionSubmitted')}</Text>
              <Button component={Link} to="/jobs" variant="default" onClick={close}>{t('jobControl.queue')}</Button>
            </Group>
          ) : (
            <Group justify="flex-end" gap="xs">
              <Button variant="default" onClick={close} data-autofocus>
                {t('duplicates.delete.cancel')}
              </Button>
              <Button
                color="red.9"
                disabled={fileCount === 0 || preview.isFetching || preview.isError || conflict || cancelled || timedOut}
                onClick={confirm}
              >
                {fileCount === 0 ? t('duplicates.delete.title') : t('duplicates.delete.confirm', { count: fileCount })}
              </Button>
            </Group>
          )}
        </Stack>
      )}
    </Modal>
  );
}
