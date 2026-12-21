import { Alert, Badge, Button, Group, Loader, SegmentedControl, Select, Stack, Text, TextInput } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useId, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { catalogName, DEFAULT_CATALOG, orderCatalogs } from '../../tagging/catalogs';
import { PreferSourceCache } from '../../tagging/PreferSourceCache';
import { CatalogSearchError } from './CatalogSearchError';
import { CoverThumbnail } from './CoverPreview';
import { ErrorNote } from './ErrorNote';
import { shownText, type FileDraft } from './fileDraft';
import { releaseEvidence, type LocalAlbum } from './matching';
import { useCatalogOptions, useEditorApi } from './queries';
import { releaseUrl, SourceLink } from './SourceLink';
import type { Catalog, EditField, EditorFile, EditorRelease, ReleaseSummary, SearchKind } from './types';
import classes from './FindRelease.module.css';

interface Search {
  source: Catalog;
  kind: SearchKind;
  q: string;
}

type FindReleaseProps = {
  local: LocalAlbum;
  /** The title of the first selected file, offered as the track search term. */
  firstTitle: string;
  chosen: ReleaseSummary | null;
  onChoose: (release: ReleaseSummary) => void;
  onSearch?: () => void;
} & ({ mode: 'cover' } | {
  mode?: 'batch' | 'single';
  release: { loading: boolean; error: unknown; data: EditorRelease | undefined; retry: () => void };
  preferCache: boolean;
  onPreferCacheChange: (preferCache: boolean) => void;
});

export function fileSearchTerms(file: EditorFile, draft: FileDraft) {
  const current = (field: EditField) => shownText(file, draft, field);
  return {
    local: {
      album: current('album'),
      artist: current('album_artist') || current('artist'),
      year: current('date').slice(0, 4),
      fileCount: 1,
    },
    firstTitle: current('title') || file.path.split('/').pop()?.replace(/\.[^.]+$/, '') || '',
  };
}

/** Searches a catalog for the album or the track of the selected files and picks one release. */
export function FindRelease(props: FindReleaseProps) {
  const { local, firstTitle, chosen, onChoose, mode = 'batch' } = props;
  const release = props.mode === 'cover' ? null : props.release;
  const { t } = useTranslation();
  const api = useEditorApi();
  const catalogs = useCatalogOptions();
  const [source, setSource] = useState<Catalog | null>(null);
  const [kind, setKind] = useState<SearchKind>(firstTitle && (mode !== 'batch' || !local.album) ? 'track' : 'album');
  const [typed, setTyped] = useState<Partial<Record<SearchKind, string>>>({});
  const [search, setSearch] = useState<{ params: Search; attempt: number } | null>(null);
  const editorId = useId();

  const available = orderCatalogs(catalogs.data ?? []);
  const selectedSource = source ?? (available.includes(DEFAULT_CATALOG) ? DEFAULT_CATALOG : (available[0] ?? null));
  const query = typed[kind] ?? (kind === 'album' ? local.album : firstTitle);

  const results = useQuery({
    queryKey: ['console', 'editor', 'search', editorId, search],
    queryFn: ({ signal }) => api.searchReleases(search!.params, signal),
    enabled: search !== null,
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });

  function clearResults() {
    setSearch(null);
    props.onSearch?.();
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (selectedSource !== null && query.trim() !== '') {
      props.onSearch?.();
      const params = { source: selectedSource, kind, q: query.trim() };
      setSearch((previous) => ({ params, attempt: (previous?.attempt ?? 0) + 1 }));
    }
  }

  if (catalogs.isPending) {
    return (
      <Group justify="center" p="lg" role="status" aria-label={t('releaseMatch.loadingCatalogs')}>
        <Loader size="sm" />
      </Group>
    );
  }
  if (catalogs.isError || available.length === 0) {
    return (
      <Alert color="yellow" variant="light" role="alert">
        {catalogs.isError ? t('releaseMatch.catalogsFailed') : t('releaseMatch.noCatalogs')}
      </Alert>
    );
  }

  return (
    <Stack gap="sm" className={classes.panel} data-batch={mode === 'batch' || undefined}>
      <form className={classes.form} onSubmit={submit} role="search" aria-label={t(mode === 'cover' ? 'onlineMatch.findCover' : 'releaseMatch.searchLabel')}>
        <Select
          label={t('releaseMatch.catalog')}
          value={selectedSource}
          data={available.map((catalog) => ({ value: catalog, label: catalogName(t, catalog) }))}
          allowDeselect={false}
          onChange={(value) => {
            if (value === selectedSource) return;
            clearResults();
            setSource(value as Catalog);
          }}
        />
        <div>
          <Text size="sm" fw={500} id={`${editorId}-kind`}>
            {t('releaseMatch.lookupKind')}
          </Text>
          <SegmentedControl
            aria-labelledby={`${editorId}-kind`}
            fullWidth
            value={kind}
            onChange={(value) => {
              clearResults();
              setKind(value as SearchKind);
            }}
            data={[
              { value: 'album', label: t('releaseMatch.kindAlbum') },
              { value: 'track', label: t('releaseMatch.kindTrack') },
            ]}
          />
        </div>
        <TextInput label={t('releaseMatch.searchTerms')} value={query}
          onChange={(event) => setTyped({ ...typed, [kind]: event.currentTarget.value })} />
        <Button type="submit" disabled={query.trim() === ''} loading={results.isFetching} aria-busy={results.isFetching}>
          {t('releaseMatch.search')}
        </Button>
      </form>
      {props.mode !== 'cover' && <PreferSourceCache checked={props.preferCache} onChange={props.onPreferCacheChange} />}

      {search === null || results.isPending ? null : results.isError ? (
        <CatalogSearchError error={results.error} source={search.params.source} />
      ) : results.data.length === 0 ? (
        <Text size="sm" c="dimmed">
          {t('releaseMatch.noResults')}
        </Text>
      ) : (
        <>
          <Text size="xs" className={classes.hint}>{t(`onlineMatch.${mode}Hint`)}</Text>
          <ul className={classes.results} aria-label={t('releaseMatch.results')}>
            {results.data.map((result, index) => {
              const evidence = releaseEvidence(result, local, null);
              const selected = chosen?.id === result.id && chosen.source === result.source;
              const descriptionId = `${editorId}-result-${index}`;
              const identifier = result.id.length > 16 ? `${result.id.slice(0, 8)}…` : result.id;
              const details = [result.date, result.country, result.format, result.catalog_number || identifier];
              return (
                <li key={`${result.source}:${result.id}`} className={classes.result} data-selected={selected || undefined}>
                  <CoverThumbnail release={result} />
                  <div className={classes.resultText} id={descriptionId}>
                    <Text fw={600} size="sm" lineClamp={2} title={result.title}>
                      {result.title}
                    </Text>
                    {result.artist && <Text size="sm" lineClamp={2} title={result.artist}>{result.artist}</Text>}
                    <Text size="xs" c="dimmed" title={result.id}>
                      <SourceLink source={result.source} title={result.title} href={releaseUrl(result)} />
                      {' · '}{details.filter(Boolean).join(' · ')}
                    </Text>
                    {evidence.length === 0 ? null : (
                      <Group gap={4} mt={4}>
                        {evidence.map((item) => (
                          <Badge key={item} size="xs" variant="light" color="green">
                            {t(`releaseMatch.evidence.${item}`)}
                          </Badge>
                        ))}
                      </Group>
                    )}
                  </div>
                  <Button
                    className={classes.choose}
                    size="sm"
                    variant={selected ? 'filled' : 'light'}
                    aria-pressed={selected}
                    aria-describedby={descriptionId}
                    aria-label={t(mode === 'cover' ? 'onlineMatch.previewCover' : 'releaseMatch.useRelease', { title: result.title })}
                    onClick={() => onChoose(result)}
                  >
                    {selected ? t('releaseMatch.chosen') : t('releaseMatch.choose')}
                  </Button>
                </li>
              );
            })}
          </ul>
        </>
      )}

      {chosen === null || release === null ? null : release.loading ? (
        <Group justify="center" role="status" aria-label={t('releaseMatch.loadingRelease')}>
          <Loader size="sm" />
        </Group>
      ) : release.error !== null && release.error !== undefined ? (
        <ErrorNote error={release.error} onRetry={release.retry} />
      ) : release.data === undefined ? null : (
        <div className={classes.detail}>
          <Text fw={600}>{release.data.release.title}</Text>
          <Text size="xs" c="dimmed">
            {t('releaseMatch.releaseTracks', { count: release.data.tracks.length })}
            {' · '}
            {releaseEvidence(release.data.release, local, release.data.tracks.length).includes('track_count')
              ? t('releaseMatch.evidence.track_count')
              : t('releaseMatch.trackCountDiffers', { count: local.fileCount })}
          </Text>
        </div>
      )}
    </Stack>
  );
}
