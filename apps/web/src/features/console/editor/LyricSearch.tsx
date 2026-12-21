import { Badge, Button, Group, NativeSelect, Stack, Text, TextInput } from '@mantine/core';
import { IconDownload, IconSearch } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../../api/ApiProvider';
import type { Api } from '../../../api/client';
import { CatalogSearchError } from './CatalogSearchError';
import { isDirty, shownText, type FileDraft } from './fileDraft';
import { LyricImport } from './LyricVersions';
import { SourceLink } from './SourceLink';
import type { EditorFile, LyricEdit } from './types';
import classes from './LyricSearch.module.css';

interface Props {
  file: EditorFile;
  draft: FileDraft;
  disabled: boolean;
  onImport: (edit: LyricEdit) => void;
  onQueue: (body: Parameters<Api['queueLyrics']>[0]) => void;
}

// The server's lyric detector uses ISO 639-2/T labels for its supported languages.
const languages = `afr aka amh ara aze bel ben bul cat ces cym dan deu ell eng epo est fas fin fra
guj heb hin hrv hun hye ind ita jav jpn kan kat khm kor lat lav lit mal mar mkd mya nep nld nob
ori pan pol por ron rus sin slk slv sna spa srp swe tam tel tgl tha tuk tur ukr urd uzb vie yid zho zul`.split(/\s+/);

function duration(ms: number) {
  const seconds = Math.round(ms / 1000);
  return Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0');
}

export function LyricSearch({ file, draft, disabled, onImport, onQueue }: Props) {
  const { t, i18n } = useTranslation();
  const api = useApi();
  const [title, setTitle] = useState(() => shownText(file, draft, 'title') || file.path.split('/').pop()?.replace(/\.[^.]+$/, '') || '');
  const [artist, setArtist] = useState(() => shownText(file, draft, 'artist') || shownText(file, draft, 'album_artist'));
  const [language, setLanguage] = useState('');
  const [searching, setSearching] = useState(false);
  const [selected, setSelected] = useState<number | null>(null);
  const [added, setAdded] = useState<string | null>(null);
  const locale = i18n.resolvedLanguage ?? i18n.language ?? 'en';
  const names = useMemo(() => new Intl.DisplayNames([locale], { type: 'language' }), [locale]);
  const options = useMemo(() => languages.map(code => ({ code, name: names.of(code) ?? code }))
    .sort((a, b) => a.name.localeCompare(b.name, locale)), [locale, names]);
  const params = { title: title.trim(), artist: artist.trim(), language: language || undefined };
  const results = useQuery({
    queryKey: ['refinement', 'lyricSearch', params],
    queryFn: ({ signal }) => api.searchLyrics({ ...params, artist: params.artist || undefined }, signal),
    enabled: searching,
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
  });
  const locked = file.locked_fields?.includes('lyrics');
  const canQueue = !disabled && !locked && !isDirty(draft) && !!params.title && !!params.artist;
  const candidate = selected === null ? undefined : results.data?.[selected];

  function reset() {
    setSearching(false);
    setSelected(null);
    setAdded(null);
  }

  return (
    <Stack gap="xs" className={classes.panel}>
      <form role="search" aria-label={t('lyricSearch.open')} className={classes.form}
        onSubmit={event => {
          event.preventDefault();
          if (!params.title || disabled || results.isFetching) return;
          setSelected(null);
          setAdded(null);
          if (searching) void results.refetch();
          else setSearching(true);
        }}>
        <TextInput label={t('editorCommon.fields.title')} size="xs" value={title} disabled={disabled}
          onChange={event => { reset(); setTitle(event.currentTarget.value); }} />
        <TextInput label={t('editorCommon.fields.artist')} size="xs" value={artist} disabled={disabled}
          onChange={event => { reset(); setArtist(event.currentTarget.value); }} />
        <NativeSelect label={t('language.label')} size="xs" value={language} disabled={disabled}
          onChange={event => { reset(); setLanguage(event.currentTarget.value); }}>
          <option value="">{t('lyricSearch.any')}</option>
          {options.map(({ code, name }) => <option key={code} value={code}>{name}</option>)}
        </NativeSelect>
        <Button size="xs" type="submit" disabled={disabled || !params.title} loading={results.isFetching}
          leftSection={<IconSearch size={15} />}>{t('releaseMatch.search')}</Button>
      </form>
      <Text size="xs" c="dimmed">{t('lyricSearch.hint')}</Text>
      {locked ? <Text size="xs">{t('editorCommon.errors.lyrics_locked')}</Text> : (
        <>
          <Button variant="default" size="xs" disabled={!canQueue} leftSection={<IconDownload size={15} />}
            onClick={() => onQueue({ ...params, file_id: file.file_id, revision: file.revision })}>
            {t('lyricSearch.queue')}
          </Button>
          <Text size="xs" c="dimmed">{t(isDirty(draft) ? 'lyricSearch.dirty' : 'lyricSearch.automatic')}</Text>
        </>
      )}
      {searching && results.isError && <CatalogSearchError source="lrclib" error={results.error} />}
      {searching && results.data?.length === 0 && <Text role="status" size="sm">{t('lyricSearch.empty')}</Text>}
      {searching && !results.isFetching && !!results.data?.length && (
        <ul className={classes.results} aria-label={t('releaseMatch.results')}>
          {results.data.map((item, index) => (
            <li key={index} className={classes.result} data-selected={selected === index || undefined}>
              <strong dir="auto">{item.title}</strong>
              <Text size="xs" c="dimmed" dir="auto">
                {[item.artist, item.album, item.duration_ms != null && duration(item.duration_ms)].filter(Boolean).join(' · ')}
              </Text>
              <Group gap={4}>
                <Badge size="sm" variant="light">{t(item.timed ? 'lyricVersions.timed' : 'lyricVersions.plain')}</Badge>
                <Text size="xs">{item.language ? names.of(item.language) : t('lyricVersions.unspecified')}</Text>
              </Group>
              <span className={classes.excerpt} dir="auto">{item.text}</span>
              <Group justify="space-between" gap="xs">
                <SourceLink source={item.source} title={item.title} href={item.source_url} />
                <Button type="button" variant="light" size="compact-xs" aria-expanded={selected === index} disabled={disabled}
                  onClick={() => { setSelected(selected === index ? null : index); setAdded(null); }}>
                  {t('lyricVersions.preview')}
                </Button>
              </Group>
            </li>
          ))}
        </ul>
      )}
      {candidate && !results.isFetching && (
        <LyricImport key={selected} target={{ mode: 'copy', version: {
          id: String(selected), language: candidate.language, kind: 'lyrics', text: candidate.text,
          timed: candidate.timed, editable: false,
        } }} disabled={disabled || !!locked} onCancel={() => setSelected(null)}
          onSave={edit => { onImport(edit); setAdded(edit.text ?? null); setSelected(null); }} />
      )}
      {added && draft.lyric_edits?.some(edit => edit.text === added) && (
        <Text size="sm" role="status">{t('lyricSearch.added')}</Text>
      )}
    </Stack>
  );
}
