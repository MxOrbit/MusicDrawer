import { Button, Checkbox, NativeSelect, Text } from '@mantine/core';
import { IconLock } from '@tabler/icons-react';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { CoverPreview } from './CoverPreview';
import { FILE_FIELDS, parseValue, storedValue } from './fields';
import { setCover, shownText, typeValue, withLyricEdits, type FileDraft } from './fileDraft';
import { fileSearchTerms, FindRelease } from './FindRelease';
import { OnlineLyrics } from './OnlineLyrics';
import { useEditorRelease } from './queries';
import { releaseValue } from './reach';
import { releaseUrl, SourceLink } from './SourceLink';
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

  return (
    <fieldset className={classes.panel} disabled={disabled}>
      <FindRelease
        mode="single"
        {...fileSearchTerms(file, draft)}
        onSearch={() => setChosen(null)}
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
      {query.data && <Release key={attempt} {...props} detail={query.data} />}
    </fieldset>
  );
}

function Release(props: Props & { detail: EditorRelease }) {
  const { detail, file, draft, disabled, onChange } = props;
  const { t } = useTranslation();
  const [index, setIndex] = useState<number | null>(null);
  const picker = useRef<HTMLSelectElement>(null);
  useEffect(() => {
    picker.current?.scrollIntoView?.({ block: 'nearest' });
  }, []);
  const { release, tracks } = detail;
  const lyricsLocked = file.locked_fields?.includes('lyrics');
  return (
    <>
      <div className={classes.release}>
        <div>
          <Text size="sm" fw={600}>{release.title}</Text>
          <Text size="xs" c="dimmed">
            <SourceLink source={release.source} title={release.title} href={releaseUrl(release)} />
            {' · '}{[release.artist, release.date, t('releaseMatch.releaseTracks', { count: tracks.length })]
              .filter(Boolean).join(' · ')}
          </Text>
        </div>
        {file.locked_fields?.includes('artwork') ? (
          <Text size="xs" c="dimmed">{t('tagging.artwork')} · {t('onlineMatch.locked')}</Text>
        ) : (
          <CoverPreview
            release={release}
            current={draft.cover}
            disabled={disabled}
            onReplace={(base64) => onChange(setCover(draft, base64))}
          />
        )}
      </div>
      {tracks.length > 0 && (
        <NativeSelect
          ref={picker}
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
          {detail.track_urls?.[index] && (
            <Text size="xs">
              <SourceLink source={release.source} title={tracks[index]?.title || release.title} href={detail.track_urls[index]} />
              {' · '}{tracks[index]?.title || t('releaseMatch.kindTrack')}
            </Text>
          )}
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
            {locked && <span className={classes.locked}><IconLock size={13} aria-hidden />{t('onlineMatch.locked')}</span>}
          </span>
          <Text size="xs" c="dimmed">{current || t('fileEdit.empty')}</Text>
          <span>{candidate}</span>
        </div>
      ))}
      {checked.length > 0 && (
        <Text size="xs" mt="xs" fw={500} role="status">
          {t('onlineMatch.toMerge', { fields: checked.map(({ field }) => t(`editorCommon.fields.${field}`)).join(' · ') })}
        </Text>
      )}
      <Button size="compact-sm" mt="xs" disabled={disabled || !checked.length} onClick={merge}>
        {t('onlineMatch.merge')}
      </Button>
    </div>
  );
}
