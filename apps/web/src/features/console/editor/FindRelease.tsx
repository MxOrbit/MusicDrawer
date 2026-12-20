import { Alert, Badge, Button, Group, Loader, SegmentedControl, Select, Stack, Text, TextInput } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useId, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { catalogName, DEFAULT_CATALOG, orderCatalogs } from '../../tagging/catalogs';
import { PreferSourceCache } from '../../tagging/PreferSourceCache';
import { ErrorNote } from './ErrorNote';
import { releaseEvidence, type LocalAlbum } from './matching';
import { useCatalogOptions, useEditorApi } from './queries';
import type { Catalog, EditorRelease, ReleaseSummary, SearchKind } from './types';
import classes from './FindRelease.module.css';

interface Search {
  source: Catalog;
  kind: SearchKind;
  q: string;
}

interface FindReleaseProps {
  local: LocalAlbum;
  /** The title of the first selected file, offered as the track search term. */
  firstTitle: string;
  chosen: ReleaseSummary | null;
  release: { loading: boolean; error: unknown; data: EditorRelease | undefined; retry: () => void };
  preferCache: boolean;
  onPreferCacheChange: (preferCache: boolean) => void;
  onChoose: (release: ReleaseSummary) => void;
}

function describe(release: ReleaseSummary): string {
  return [release.artist, release.date, release.country, release.format, release.catalog_number].filter((part) => !!part).join(' · ');
}

/** Searches a catalog for the album or the track of the selected files and picks one release. */
export function FindRelease({ local, firstTitle, chosen, release, preferCache, onPreferCacheChange, onChoose }: FindReleaseProps) {
  const { t } = useTranslation();
  const api = useEditorApi();
  const catalogs = useCatalogOptions();
  const [source, setSource] = useState<Catalog | null>(null);
  const [kind, setKind] = useState<SearchKind>(local.album || !firstTitle ? 'album' : 'track');
  const [typed, setTyped] = useState<string | null>(null);
  const [search, setSearch] = useState<{ params: Search; attempt: number } | null>(null);
  const editorId = useId();

  const available = orderCatalogs(catalogs.data ?? []);
  const selectedSource = source ?? (available.includes(DEFAULT_CATALOG) ? DEFAULT_CATALOG : (available[0] ?? null));
  const query = typed ?? (kind === 'album' ? local.album : firstTitle);

  const results = useQuery({
    queryKey: ['console', 'editor', 'search', editorId, search?.attempt],
    queryFn: ({ signal }) => api.searchReleases(search!.params, signal),
    enabled: search !== null,
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    if (selectedSource !== null && query.trim() !== '') {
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
    <Stack gap="md">
      <form className={classes.form} onSubmit={submit} role="search" aria-label={t('releaseMatch.searchLabel')}>
        <Select
          label={t('releaseMatch.catalog')}
          value={selectedSource}
          data={available.map((catalog) => ({ value: catalog, label: catalogName(t, catalog) }))}
          allowDeselect={false}
          onChange={(value) => setSource(value as Catalog)}
        />
        <div>
          <Text size="sm" fw={500} id="release-kind-label">
            {t('releaseMatch.lookupKind')}
          </Text>
          <SegmentedControl
            aria-labelledby="release-kind-label"
            value={kind}
            onChange={(value) => {
              setKind(value as SearchKind);
              setTyped(null);
            }}
            data={[
              { value: 'album', label: t('releaseMatch.kindAlbum') },
              { value: 'track', label: t('releaseMatch.kindTrack') },
            ]}
          />
        </div>
        <TextInput label={t('releaseMatch.searchTerms')} value={query} onChange={(event) => setTyped(event.currentTarget.value)} />
        <Button type="submit" disabled={query.trim() === ''} loading={results.isFetching}>
          {t('releaseMatch.search')}
        </Button>
      </form>
      <PreferSourceCache checked={preferCache} onChange={onPreferCacheChange} />

      {search === null ? null : results.isPending ? (
        <Group justify="center" role="status" aria-label={t('releaseMatch.searching')}>
          <Loader size="sm" />
        </Group>
      ) : results.isError ? (
        <ErrorNote error={results.error} />
      ) : results.data.length === 0 ? (
        <Text size="sm" c="dimmed">
          {t('releaseMatch.noResults')}
        </Text>
      ) : (
        <ul className={classes.results} aria-label={t('releaseMatch.results')}>
          {results.data.map((result) => {
            const evidence = releaseEvidence(result, local, null);
            const selected = chosen?.id === result.id && chosen.source === result.source;
            return (
              <li key={`${result.source}:${result.id}`} className={classes.result} data-selected={selected || undefined}>
                <div className={classes.resultText}>
                  <Text fw={600} size="sm">
                    {result.title}
                  </Text>
                  <Text size="xs" c="dimmed">
                    {describe(result)}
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
                  size="compact-sm"
                  variant={selected ? 'filled' : 'default'}
                  aria-pressed={selected}
                  aria-label={t('releaseMatch.useRelease', { title: result.title })}
                  onClick={() => onChoose(result)}
                >
                  {selected ? t('releaseMatch.chosen') : t('releaseMatch.choose')}
                </Button>
              </li>
            );
          })}
        </ul>
      )}

      {chosen === null ? null : release.loading ? (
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
