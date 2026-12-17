import { Alert, Button, Group, Loader, Stack, Text, Title } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { useMutation } from '@tanstack/react-query';
import { useEffect, useId, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { LibraryDeleteEntry, LibraryDeletePreview, LibraryDeleteScope } from '../../api/library';
import type { Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { PageControls } from '../cleanup/CleanupPaging';
import { errorLabel } from '../jobs/labels';
import classes from './LibraryDeletion.module.css';
import { MotionModal as Modal } from '../../app/MotionModal';

const PREVIEW_PAGE_SIZE = 50;
const PATH_KINDS: readonly LibraryDeleteEntry['kind'][] = ['audio', 'lyrics', 'attachment', 'directory', 'managed_link', 'symlink'];

function PreviewPaths({ paths, label }: { paths: LibraryDeleteEntry[]; label: string }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const heading = useId();
  const [page, setPage] = useState(1);
  const grouped = useMemo(() => PATH_KINDS.flatMap((kind) => paths.filter((item) => item.kind === kind)), [paths]);
  const visible = grouped.slice((page - 1) * PREVIEW_PAGE_SIZE, page * PREVIEW_PAGE_SIZE);

  return (
    <section aria-labelledby={heading} className={classes.previewSection}>
      <Group gap="xs">
        <Title order={3} size="h6" id={heading}>{label}</Title>
        <Text size="xs" c="dimmed">{format.number(paths.length)}</Text>
      </Group>
      {paths.length > PREVIEW_PAGE_SIZE ? (
        <PageControls page={page} total={paths.length} pageSize={PREVIEW_PAGE_SIZE} label={label} onChange={setPage} />
      ) : null}
      {PATH_KINDS.map((kind) => {
        const items = visible.filter((item) => item.kind === kind);
        if (items.length === 0) return null;
        return (
          <div className={classes.kind} key={kind}>
            <Title order={4} size="xs" className={classes.kindTitle}>{t(`libraryDeletion.kind.${kind}`)}</Title>
            <ul className={classes.previewPaths}>
              {items.map(({ path }) => <li key={path}><bdi>{path || t('directoryPicker.root')}</bdi></li>)}
            </ul>
          </div>
        );
      })}
    </section>
  );
}

export function LibraryDeletionModal({ scope, onClose, onQueued }: {
  scope: LibraryDeleteScope;
  onClose: (restoreFocus?: boolean) => void;
  onQueued: (job: Job) => void;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const narrow = useMediaQuery('(max-width: 36em)', false, { getInitialValueInEffect: false });
  const [preview, setPreview] = useState<LibraryDeletePreview | null>(null);
  const [changed, setChanged] = useState(false);
  const requested = useRef(false);
  const submitting = useRef(false);
  const cancelButton = useRef<HTMLButtonElement>(null);
  const jobLink = useRef<HTMLAnchorElement>(null);

  const load = useMutation({
    mutationFn: () => api.previewLibraryDeletion(scope),
    onSuccess: setPreview,
    retry: false,
  });
  const loadPreview = load.mutate;
  useEffect(() => {
    if (requested.current) return;
    requested.current = true;
    loadPreview();
  }, [loadPreview]);

  const submit = useMutation({
    mutationFn: ({ confirmation_id, fingerprint }: LibraryDeletePreview) =>
      api.submitLibraryDeletion({ scope, confirmation_id, fingerprint }),
    onSuccess: onQueued,
    onError: (error) => {
      submitting.current = false;
      if (error instanceof ApiError && error.code === 'library_delete_changed') {
        setPreview(null);
        setChanged(true);
        loadPreview();
      } else if (error instanceof ApiError && error.code === 'library_delete_unavailable') {
        setPreview(null);
      }
      requestAnimationFrame(() => cancelButton.current?.focus());
    },
    retry: false,
  });

  const job = submit.data;
  useEffect(() => {
    if (job) jobLink.current?.focus();
  }, [job]);

  const close = () => {
    if (!submitting.current || job) onClose();
  };
  const hideSubmitError = submit.error instanceof ApiError && submit.error.code === 'library_delete_changed';
  const error = load.error ?? (hideSubmitError ? null : submit.error);
  const failureText = error instanceof ApiError ? errorLabel(t, error) : t(preview ? 'libraryDeletion.submitFailed' : 'libraryDeletion.previewFailed');

  return (
    <Modal
      opened
      centered
      size="lg"
      fullScreen={narrow}
      title={t(job ? 'libraryDeletion.queuedTitle' : scope.kind === 'album' ? 'libraryDeletion.albumTitle' : 'libraryDeletion.tracksTitle')}
      onClose={close}
      withCloseButton={false}
      closeOnClickOutside={false}
      closeOnEscape={!submit.isPending}
      returnFocus={false}
      classNames={{ content: classes.dialog, body: classes.dialogBody, title: classes.dialogTitle }}
    >
      {job ? (
        <Stack gap="sm">
          <Text size="sm" role="status">{t('queue.deletionSubmitted')}</Text>
          <Group gap="xs" justify="flex-end" className={classes.actions}>
            <Button variant="default" onClick={close}>{t('inspector.close')}</Button>
            <Button component={Link} ref={jobLink} to={`/jobs/${encodeURIComponent(job.id)}`} onClick={(event) => {
              if (event.button === 0 && !event.metaKey && !event.ctrlKey && !event.shiftKey && !event.altKey) onClose(false);
            }}>{t('libraryDeletion.viewJob')}</Button>
          </Group>
        </Stack>
      ) : (
        <>
          {changed ? <Alert color="yellow" role="status" p="xs">{t('libraryDeletion.changed')}</Alert> : null}
          {load.isPending ? (
            <Group gap="xs" role="status">
              <Loader size="xs" aria-hidden />
              <Text size="sm">{t('libraryDeletion.loading')}</Text>
            </Group>
          ) : null}
          {preview !== null ? (
            <>
              {preview.directory != null ? (
                <Text size="xs" c="dimmed" ff="monospace" className={classes.folder}><bdi>{preview.directory || t('directoryPicker.root')}</bdi></Text>
              ) : null}
              {preview.items.length === 0 ? <Text size="sm" role="status">{t('libraryDeletion.empty')}</Text> : (
                <Text size="sm">{t('libraryDeletion.irreversible')}</Text>
              )}
              {preview.items.length + preview.retained.length > 0 ? (
                <div key={preview.confirmation_id} className={classes.pathScroll} tabIndex={0} role="region" aria-label={t('libraryDeletion.pathList')}>
                  {preview.items.length > 0 ? <PreviewPaths paths={preview.items} label={t('libraryDeletion.remove')} /> : null}
                  {preview.retained.length > 0 ? <PreviewPaths paths={preview.retained} label={t('libraryDeletion.retain')} /> : null}
                </div>
              ) : null}
            </>
          ) : null}
          {error ? (
            <Alert color="red" role="alert" p="xs">
              <Group gap="xs" justify="space-between">
                <Text size="sm">{failureText}</Text>
                {preview === null && !load.isPending ? <Button size="compact-sm" variant="default" onClick={() => {
                  submit.reset();
                  loadPreview();
                }}>{t('detail.retry')}</Button> : null}
              </Group>
            </Alert>
          ) : null}
          <Group gap="xs" justify="flex-end" className={classes.actions}>
            <Button ref={cancelButton} variant="default" disabled={submit.isPending} onClick={close} data-autofocus>{t('controls.cancel')}</Button>
            <Button
              color="red.9"
              loading={submit.isPending}
              disabled={!preview?.items.length || load.isPending}
              onClick={() => {
                if (!preview?.items.length || submitting.current) return;
                submitting.current = true;
                submit.mutate(preview);
              }}
            >{t('libraryDeletion.confirm')}</Button>
          </Group>
        </>
      )}
    </Modal>
  );
}
