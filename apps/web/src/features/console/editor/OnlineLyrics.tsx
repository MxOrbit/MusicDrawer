import { Button, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../../api/ApiProvider';
import type { LyricEdit } from '../../../api/types';
import { ErrorNote } from './ErrorNote';
import { LyricImport } from './LyricVersions';
import type { EditorFile, EditorRelease } from './types';

interface Props {
  file: EditorFile;
  release: EditorRelease;
  trackIndex: number;
  disabled: boolean;
  onImport: (edit: LyricEdit) => void;
}

export function OnlineLyrics(props: Props) {
  return <Lookup key={JSON.stringify([props.file.file_id, props.release.revision, props.trackIndex])} {...props} />;
}

function Lookup({ file, release, trackIndex, disabled, onImport }: Props) {
  const { t } = useTranslation();
  const api = useApi();
  const [open, setOpen] = useState(false);
  const { source, id } = release.release;
  const query = useQuery({
    queryKey: ['refinement', 'lyrics', source, id, release.revision, trackIndex, file.file_id, file.revision],
    queryFn: ({ signal }) => api.getReleaseLyrics(source, id, {
      file_id: file.file_id, revision: release.revision, track_index: trackIndex,
    }, signal),
    enabled: open && !disabled,
    retry: false,
    staleTime: Infinity,
    gcTime: 0,
  });

  if (!open || query.isPending) {
    return (
      <Button variant="light" size="compact-sm" disabled={disabled} loading={open && query.isFetching} onClick={() => setOpen(true)}>
        {t('editorCommon.findLyrics')}
      </Button>
    );
  }
  if (query.isError) return <ErrorNote error={query.error} onRetry={() => void query.refetch()} />;
  if (!query.data) return <Text size="sm" c="dimmed">{t('lyricVersions.empty')}</Text>;

  return (
    <LyricImport
      target={{ mode: 'copy', version: { id: release.revision, kind: 'lyrics', timed: false, editable: false, text: query.data } }}
      disabled={disabled}
      onCancel={() => setOpen(false)}
      onSave={(edit) => {
        onImport(edit);
        setOpen(false);
      }}
    />
  );
}
