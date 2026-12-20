import { Button, Checkbox, Group, Loader, NativeSelect, Text } from '@mantine/core';
import { IconLock } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { catalogName } from '../../tagging/catalogs';
import { ErrorNote } from './ErrorNote';
import { FILE_FIELDS, parseValue, storedValue } from './fields';
import { coverMime, MAX_COVER_BYTES, setCover, shownText, typeValue, withLyricEdits, type FileDraft } from './fileDraft';
import { FindRelease } from './FindRelease';
import { OnlineLyrics } from './OnlineLyrics';
import { useEditorApi, useEditorRelease } from './queries';
import { releaseValue } from './reach';
import type { EditField, EditorFile, EditorRelease, ReleaseSummary } from './types';
import classes from './OnlineMatch.module.css';

interface Props {
  file: EditorFile;
  draft: FileDraft;
  onChange: (next: FileDraft) => void;
  disabled: boolean;
}

export function OnlineMatch(props: Props) {
  return <Search key={JSON.stringify([props.file.file_id, props.file.revision])} {...props} />;
}

function Search(props: Props) {
  const { file, draft, disabled } = props;
  const [chosen, setChosen] = useState<ReleaseSummary | null>(null);
  const [preferCache, setPreferCache] = useState(true);
  const [attempt, setAttempt] = useState(0);
  const query = useEditorRelease(chosen?.source ?? null, chosen?.id ?? null, preferCache, attempt);
  const current = (field: EditField) => shownText(file, draft, field);
  const local = {
    album: current('album'),
    artist: current('album_artist') || current('artist'),
    year: current('date').slice(0, 4),
    fileCount: 1,
  };

  return (
    <fieldset className={classes.panel} disabled={disabled}>
      <div className={classes.search} onSubmitCapture={() => setChosen(null)}>
        <FindRelease
          local={local}
          firstTitle={current('title') || file.path.split('/').pop()?.replace(/\.[^.]+$/, '') || ''}
          chosen={chosen}
          preferCache={preferCache}
          onPreferCacheChange={setPreferCache}
          onChoose={(release) => {
            setChosen(release);
            setAttempt((value) => value + 1);
          }}
          release={{
            loading: query.isPending,
            error: query.error,
            retry: () => void query.refetch(),
            // This editor shows a track picker in place of the batch file count comparison.
            data: undefined,
          }}
        />
      </div>
      {query.data && <Release key={attempt} {...props} detail={query.data} />}
    </fieldset>
  );
}

function Release(props: Props & { detail: EditorRelease }) {
  const { detail, file, draft, disabled, onChange } = props;
  const { t } = useTranslation();
  const [index, setIndex] = useState<number | null>(null);
  const { release, tracks } = detail;
  const lyricsLocked = file.locked_fields?.includes('lyrics');
  return (
    <>
      <div className={classes.release}>
        <div>
          <Text size="sm" fw={600}>{release.title}</Text>
          <Text size="xs" c="dimmed">
            {[catalogName(t, release.source), release.artist, release.date, t('releaseMatch.releaseTracks', { count: tracks.length })]
              .filter(Boolean).join(' · ')}
          </Text>
        </div>
        {file.locked_fields?.includes('artwork') ? (
          <Text size="xs" c="dimmed">{t('tagging.artwork')} · {t('onlineMatch.locked')}</Text>
        ) : (
          <ReleaseCover {...props} />
        )}
      </div>
      {tracks.length > 0 && (
        <NativeSelect
          size="sm"
          aria-label={t('releaseMatch.kindTrack')}
          value={index ?? ''}
          disabled={disabled}
          onChange={(event) => setIndex(event.currentTarget.value === '' ? null : Number(event.currentTarget.value))}
        >
          <option value="">{t('onlineMatch.chooseTrack')}</option>
          {tracks.map((track, position) => (
            <option key={position} value={position}>
              {[[track.disc, track.track ?? position + 1].filter(Boolean).join('-'), track.title, track.artist].filter(Boolean).join(' · ')}
            </option>
          ))}
        </NativeSelect>
      )}
      {index !== null && (
        <>
          <Compare key={index} {...props} index={index} />
          <OnlineLyrics
            file={file}
            release={detail}
            trackIndex={index}
            disabled={disabled || !!lyricsLocked}
            onImport={(edit) => onChange(withLyricEdits(draft, [...(draft.lyric_edits ?? []), edit]))}
          />
        </>
      )}
    </>
  );
}

function Compare({ detail, index, file, draft, disabled, onChange }: Props & { detail: EditorRelease; index: number }) {
  const { t } = useTranslation();
  const [selected, setSelected] = useState<EditField[]>([]);
  const track = detail.tracks[index]!;
  const rows = FILE_FIELDS.flatMap((field) => {
    if (field === 'lyrics') return [];
    const value = releaseValue(detail, field, index) ?? storedValue(track, field);
    if (value === null) return [];
    const parsed = parseValue(field, String(value));
    if (parsed.error) return [];
    const candidate = String(parsed.value);
    const current = shownText(file, draft, field);
    const locked = file.locked_fields?.includes(field);
    return [{ field, candidate, current, locked, available: !locked && current !== candidate }];
  });
  const available = rows.filter((row) => row.available);
  const checked = available.filter((row) => selected.includes(row.field));

  function merge() {
    let next = draft;
    for (const { field, candidate } of checked) {
      next = typeValue(file, next, field, candidate);
    }
    onChange(next);
    setSelected([]);
  }

  if (rows.length === 0) return <Text size="xs" c="dimmed">{t('releaseMatch.noFieldsProvided')}</Text>;
  return (
    <div>
      <div className={classes.row}>
        <Checkbox
          size="xs"
          aria-label={t('tagging.selectAllFields')}
          disabled={disabled || !available.length}
          checked={checked.length > 0 && checked.length === available.length}
          indeterminate={checked.length > 0 && checked.length < available.length}
          onChange={(event) => setSelected(event.currentTarget.checked ? available.map((row) => row.field) : [])}
        />
        <span>{t('fileEdit.tagList')}</span>
        <span>{t('onlineMatch.current')}</span>
        <span>{t('onlineMatch.candidate')}</span>
      </div>
      {rows.map(({ field, candidate, current, locked, available }) => (
        <div className={classes.row} key={field} data-selected={available && selected.includes(field) || undefined}>
          <Checkbox
            size="xs"
            aria-label={t(`editorCommon.fields.${field}`)}
            disabled={disabled || !available}
            checked={available && selected.includes(field)}
            onChange={(event) => setSelected(event.currentTarget.checked ? [...selected, field] : selected.filter((f) => f !== field))}
          />
          <span>
            {t(`editorCommon.fields.${field}`)}
            {locked && <IconLock size={14} role="img" aria-label={t('onlineMatch.locked')} />}
          </span>
          <Text size="xs" c="dimmed">{current || t('fileEdit.empty')}</Text>
          <span>{candidate}</span>
        </div>
      ))}
      <Button size="compact-sm" mt="xs" disabled={disabled || !checked.length} onClick={merge}>
        {t('onlineMatch.merge')}
      </Button>
    </div>
  );
}

function readCover(blob: Blob) {
  return new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result).split(',')[1] ?? '');
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(blob);
  });
}

function ReleaseCover({ detail, draft, disabled, onChange }: Props & { detail: EditorRelease }) {
  const { t } = useTranslation();
  const api = useEditorApi();
  const [failed, setFailed] = useState(false);
  const { source, id } = detail.release;
  const query = useQuery({
    queryKey: ['refinement', 'cover', source, id, detail.revision],
    queryFn: async ({ signal }) => {
      const blob = await api.getReleaseCover(source, id, signal);
      if (!blob) return null;
      if (blob.size > MAX_COVER_BYTES) return { error: 'onlineMatch.tooLarge' };
      const base64 = await readCover(blob);
      const mime = coverMime(base64);
      if (!mime) return { error: 'onlineMatch.invalidCover' };
      return { base64, mime };
    },
    enabled: !disabled,
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
  });
  if (query.isFetching) return <Loader size="xs" />;
  if (query.isError) return <ErrorNote error={query.error} onRetry={() => void query.refetch()} />;
  const cover = query.data;
  if (!cover) return null;
  if (failed || !cover.base64) return <Text size="xs" c="red" role="alert">{t(cover.error ?? 'onlineMatch.invalidCover')}</Text>;
  const { base64, mime } = cover;
  return (
    <Group gap="xs">
      <img className={classes.cover} src={`data:${mime};base64,${base64}`} alt={t('tagging.artwork')} onError={() => setFailed(true)} />
      <Button size="compact-xs" variant="light" disabled={disabled || draft.cover === base64} onClick={() => onChange(setCover(draft, base64))}>
        {t('onlineMatch.useCover')}
      </Button>
    </Group>
  );
}
