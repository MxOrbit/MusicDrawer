import { Alert, Button, Group, Loader, Modal, Stack, Text, TextInput } from '@mantine/core';
import { IconCopy, IconMusic } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { ViewerFile } from '../../api/client';
import { ApiError } from '../../api/errors';
import { useFormatters } from '../../i18n/format';
import { baseName } from '../library/paths';
import { SelectionEditor } from '../refinement/SelectionEditor';
import classes from './ViewerModal.module.css';

interface ViewerModalProps {
  path: string | null;
  onClose: () => void;
  initialMode?: 'view' | 'edit';
  restoreFocus?: () => void;
}

export function ViewerModal({ path, onClose, initialMode = 'view', restoreFocus }: ViewerModalProps) {
  const { t } = useTranslation();
  return (
    <Modal opened={path !== null} onClose={onClose}
      returnFocus={restoreFocus === undefined} onExitTransitionEnd={restoreFocus}
      title={path === null ? undefined : baseName(path)}
      closeButtonProps={{ 'aria-label': t('viewer.close') }} size="lg">
      {path !== null && <ViewerWorkspace key={path} path={path} onClose={onClose} initialMode={initialMode} />}
    </Modal>
  );
}

function ViewerWorkspace({ path, initialMode, onClose }: {path: string; initialMode: 'view' | 'edit'; onClose: () => void}) {
  const { t } = useTranslation();
  const [mode, setMode] = useState(initialMode);
  if (mode === 'edit') {
    return <Stack gap="sm">
      <Button variant="subtle" size="compact-sm" style={{alignSelf:'flex-start'}} onClick={() => setMode('view')}>
        {t('viewer.details')}
      </Button>
      <SelectionEditor paths={[path]} onSaved={onClose}/>
    </Stack>;
  }
  return <ViewerContent path={path} onEdit={() => setMode('edit')} />;
}

function ViewerContent({ path, onEdit }: {path:string; onEdit:() => void}) {
  const { t } = useTranslation();
  const api = useApi();
  const query = useQuery({
    queryKey: ['viewer', path],
    queryFn: ({ signal }) => api.getViewerFile(path, signal),
    gcTime: 0,
    refetchOnMount: 'always',
    refetchOnWindowFocus: false,
    retry: false,
  });

  if (query.isPending || query.isFetching) {
    return (
      <Group justify="center" p="md" role="status" aria-label={t('viewer.loading')}>
        <Loader size="sm" />
      </Group>
    );
  }

  const retry = () => void query.refetch();
  if (query.isError) {
    const key = query.error instanceof ApiError && query.error.status === 404 ? 'viewer.unavailable' : 'viewer.loadFailed';
    return (
      <Alert color="red" role="alert">
        <Group justify="space-between">
          <Text size="sm">{t(key)}</Text>
          <Button variant="default" size="compact-sm" onClick={retry}>{t('files.retry')}</Button>
        </Group>
      </Alert>
    );
  }
  return <FileDetails key={query.data.revision} file={query.data} reload={retry} onEdit={onEdit} />;
}

function FileDetails({
  file,
  reload,
  onEdit,
}: { onEdit: () => void; file: ViewerFile; reload: () => void }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const api = useApi();
  const pathInput = useRef<HTMLInputElement>(null);
  const [copyStatus, setCopyStatus] = useState<'copied' | 'manual' | null>(null);
  const [coverFailed, setCoverFailed] = useState(false);
  const [audioFailed, setAudioFailed] = useState(false);
  const tagFields = ['title', 'artist', 'album', 'album_artist', 'date', 'disc', 'track'] as const;
  const tags = tagFields.map((field) => {
    const value = file.media[field];
    return [t(`refinement.fields.${field}`), typeof value === 'number' ? format.number(value) : value] as const;
  });
  const audio = [
    [t('viewer.format'), file.format],
    [t('duplicates.row.duration'), file.duration_ms == null ? null : format.duration(file.duration_ms)],
    [t('duplicates.row.size'), format.fileSize(file.size)],
    [t('duplicates.row.bitrate'), file.bitrate_kbps == null ? null : t('duplicates.kbps', { value: format.number(file.bitrate_kbps) })],
    [t('duplicates.row.sampleRate'), file.sample_rate == null ? null : t('duplicates.hertz', { value: format.number(file.sample_rate) })],
    [t('duplicates.row.bitDepth'), file.bit_depth == null ? null : t('duplicates.bits', { value: format.number(file.bit_depth) })],
    [t('duplicates.row.channels'), file.channels == null ? null : format.number(file.channels)],
  ] as const;

  async function copyPath() {
    try {
      await navigator.clipboard.writeText(file.path);
      setCopyStatus('copied');
    } catch {
      pathInput.current?.focus();
      pathInput.current?.select();
      setCopyStatus('manual');
    }
  }

  return (
    <Stack gap="md">
      <div>
        <Group align="end" gap="xs" wrap="nowrap">
          <TextInput
            className={classes.path}
            label={t('viewer.path')}
            ref={pathInput}
            value={file.path}
            readOnly
            dir="auto"
          />
          <Button variant="default" onClick={onEdit}>{t('refinement.heading')}</Button>
          <Button variant="default" leftSection={<IconCopy size={16} aria-hidden />} onClick={() => void copyPath()}>
            {t('viewer.copy')}
          </Button>
        </Group>
        {copyStatus === null ? null : (
          <Text size="xs" c="dimmed" mt={4} role="status">
            {t(copyStatus === 'copied' ? 'viewer.copied' : 'viewer.copyManually')}
          </Text>
        )}
      </div>

      <audio
        className={classes.audio}
        aria-label={t('viewer.playback')}
        controls
        preload="none"
        src={api.viewerAudioUrl(file.path, file.revision)}
        onError={() => setAudioFailed(true)}
      />
      {audioFailed ? (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('viewer.playFailed')}</Text>
            <Button variant="default" size="compact-sm" onClick={reload}>{t('files.retry')}</Button>
          </Group>
        </Alert>
      ) : null}

      <div className={classes.metadata}>
        {file.media.has_cover && !coverFailed ? (
          <img
            className={classes.cover}
            src={api.viewerCoverUrl(file.path, file.revision)}
            alt={t('refinement.coverOf', { name: baseName(file.path) })}
            onError={() => setCoverFailed(true)}
          />
        ) : (
          <div className={classes.coverPlaceholder}>
            <IconMusic size={24} aria-hidden />
            <Text size="xs" ta="center">{t('refinement.noCover')}</Text>
          </div>
        )}
        <Fields entries={tags} empty={t('files.noTags')} />
      </div>
      <Fields entries={audio} />

    </Stack>
  );
}

function Fields({ entries, empty }: { entries: readonly (readonly [string, string | null | undefined])[]; empty?: string }) {
  const present = entries.filter(([, value]) => value != null && value !== '');
  if (present.length === 0) {
    return <Text size="sm" c="dimmed">{empty}</Text>;
  }
  return (
    <dl className={classes.fields}>
      {present.map(([label, value]) => (
        <div key={label} className={classes.field}>
          <dt>{label}</dt>
          <dd dir="auto">{value}</dd>
        </div>
      ))}
    </dl>
  );
}
