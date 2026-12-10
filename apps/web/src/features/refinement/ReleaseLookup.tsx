import { Alert, Badge, Button, Group, Loader, SegmentedControl, Select, Stack, Text, TextInput, Title } from '@mantine/core';
import { useMemo, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Catalog, RefinementFile, ReleaseSummary, SearchKind } from '../../api/refinement';
import { errorLabel } from '../jobs/labels';
import { catalogName, DEFAULT_CATALOG } from '../tagging/catalogs';
import { editMany, effectiveValue, type EditsByPath } from './edits';
import { releaseEvidence, type LocalAlbum } from './mapping';
import { useCatalogs, useRelease, useReleaseSearch, type ReleaseSearch } from './queries';
import { TrackMapping } from './TrackMapping';
import classes from './ReleaseLookup.module.css';
function text(value: string | number | null | undefined): string {
  return value === null || value === undefined ? '' : String(value);
}

interface ReleaseLookupProps {
  targets: readonly RefinementFile[];
  activeFile: RefinementFile | null;
  edits: EditsByPath;
  onEditsChange: (edits: EditsByPath) => void;
}

function describeRelease(release: ReleaseSummary): string {
  return [release.artist, release.date, release.country, release.format, release.catalog_number]
    .filter((part) => !!part)
    .join(' · ');
}

/** Searches a catalog for the album or track of the local files and maps its tracks onto them. */
export function ReleaseLookup({ targets, activeFile, edits, onEditsChange }: ReleaseLookupProps) {
  const { t } = useTranslation();
  const catalogs = useCatalogs();
  const [source, setSource] = useState<Catalog | null>(null);
  const [kind, setKind] = useState<SearchKind>('album');
  const [typedQuery, setTypedQuery] = useState<string | null>(null);
  const [search, setSearch] = useState<ReleaseSearch | null>(null);
  const [chosen, setChosen] = useState<ReleaseSummary | null>(null);

  const available = catalogs.data ?? [];
  const selectedSource = source ?? (available.includes(DEFAULT_CATALOG) ? DEFAULT_CATALOG : (available[0] ?? null));

  const local = useMemo<LocalAlbum>(() => {
    function knownValue(field: 'album' | 'album_artist' | 'artist' | 'date') {
      const values = new Set<string>();
      for (const file of targets) {
        const value = text(effectiveValue(file, edits[file.path] ?? {}, field)).trim();
        if (value) {
          values.add(field === 'date' ? value.slice(0, 4) : value);
        }
      }
      return values.size === 1 ? [...values][0] ?? '' : '';
    }
    return {
      album: knownValue('album'),
      artist: knownValue('album_artist') || knownValue('artist'),
      year: knownValue('date'),
      fileCount: targets.length,
    };
  }, [targets, edits]);

  const suggestedQuery =
    kind === 'album'
      ? local.album
      : activeFile === null
        ? ''
        : text(effectiveValue(activeFile, edits[activeFile.path] ?? {}, 'title'));
  const query = typedQuery ?? suggestedQuery;
  const mappedFiles = useMemo(() => (kind === 'track' && activeFile !== null ? [activeFile] : targets), [kind, activeFile, targets]);

  const results = useReleaseSearch(search);
  const detail = useRelease(chosen?.source ?? null, chosen?.id ?? null);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (selectedSource === null || query.trim() === '') {
      return;
    }
    setChosen(null);
    setSearch({ source: selectedSource, kind, q: query.trim() });
  }

  function applyAlbumDetails(release: ReleaseSummary) {
    let next = edits;
    const details = [
      ['album', release.title],
      ['album_artist', release.artist],
      ['date', release.date],
      ['release_id', release.source === 'musicbrainz' ? release.id : null],
    ] as const;
    for (const [field, value] of details) {
      if (value) {
        next = editMany(mappedFiles, next, field, { kind: 'set', value });
      }
    }
    onEditsChange(next);
  }

  if (catalogs.isPending) {
    return (
      <Group justify="center" p="lg" role="status" aria-label={t('refinement.loadingCatalogs')}>
        <Loader size="sm" />
      </Group>
    );
  }
  if (catalogs.isError || available.length === 0) {
    return (
      <Alert color="yellow" role="alert">
        {catalogs.error instanceof ApiError ? errorLabel(t, catalogs.error) : t('refinement.noCatalogs')}
      </Alert>
    );
  }

  return (
    <Stack gap="md">
      <form onSubmit={submit} className={classes.form} role="search" aria-label={t('refinement.lookupHeading')}>
        <Select
          label={t('refinement.catalog')}
          value={selectedSource}
          data={available.map((catalog) => ({ value: catalog, label: catalogName(t, catalog) }))}
          allowDeselect={false}
          onChange={(value) => setSource(value as Catalog)}
          comboboxProps={{ withinPortal: true }}
        />
        <div>
          <Text size="sm" fw={500} id="lookup-kind-label">
            {t('refinement.lookupKind')}
          </Text>
          <SegmentedControl
            aria-labelledby="lookup-kind-label"
            value={kind}
            onChange={(value) => {
              setKind(value as SearchKind);
              setTypedQuery(null);
            }}
            data={[
              { value: 'album', label: t('refinement.kindAlbum') },
              { value: 'track', label: t('refinement.kindTrack') },
            ]}
          />
        </div>
        <TextInput
          className={classes.query}
          label={t('refinement.searchTerms')}
          value={query}
          onChange={(event) => setTypedQuery(event.currentTarget.value)}
        />
        <Button type="submit" disabled={query.trim() === ''} loading={results.isFetching}>
          {t('refinement.search')}
        </Button>
      </form>

      {search === null ? null : results.isPending ? (
        <Group justify="center" role="status" aria-label={t('refinement.searching')}>
          <Loader size="sm" />
        </Group>
      ) : results.isError ? (
        <Alert color="red" role="alert">
          {results.error instanceof ApiError ? errorLabel(t, results.error) : t('refinement.searchFailed')}
        </Alert>
      ) : results.data.length === 0 ? (
        <Text size="sm" c="dimmed">
          {t('refinement.noResults')}
        </Text>
      ) : (
        <ul className={classes.results} aria-label={t('refinement.results')}>
          {results.data.map((release) => {
            const evidence = releaseEvidence(release, local, null);
            const selected = chosen?.id === release.id && chosen.source === release.source;
            return (
              <li key={`${release.source}:${release.id}`} className={classes.result} data-selected={selected || undefined}>
                <div className={classes.resultText}>
                  <Text fw={600} size="sm">
                    {release.title}
                  </Text>
                  <Text size="xs" c="dimmed">
                    {describeRelease(release)}
                  </Text>
                  {evidence.length === 0 ? null : (
                    <Group gap={4} mt={4}>
                      {evidence.map((item) => (
                        <Badge key={item} size="xs" variant="light" color="green">
                          {t(`refinement.releaseEvidence.${item}`)}
                        </Badge>
                      ))}
                    </Group>
                  )}
                </div>
                <Button
                  size="compact-sm"
                  variant={selected ? 'filled' : 'default'}
                  aria-pressed={selected}
                  aria-label={t('refinement.useRelease', { title: release.title })}
                  onClick={() => setChosen(release)}
                >
                  {selected ? t('refinement.chosen') : t('refinement.choose')}
                </Button>
              </li>
            );
          })}
        </ul>
      )}

      {chosen === null ? null : detail.isPending ? (
        <Group justify="center" role="status" aria-label={t('refinement.loadingRelease')}>
          <Loader size="sm" />
        </Group>
      ) : detail.isError ? (
        <Alert color="red" role="alert">
          {detail.error instanceof ApiError ? errorLabel(t, detail.error) : t('refinement.releaseFailed')}
        </Alert>
      ) : (
        <Stack gap="sm" className={classes.detail}>
          <div>
            <Title order={3} size="h5">
              {detail.data.release.title}
            </Title>
            <Text size="xs" c="dimmed">
              {t('refinement.releaseTracks', { count: detail.data.tracks.length })}
              {' · '}
              {releaseEvidence(detail.data.release, local, detail.data.tracks.length).includes('track_count')
                ? t('refinement.releaseEvidence.track_count')
                : t('refinement.trackCountDiffers', { files: mappedFiles.length })}
            </Text>
          </div>
          <Group>
            <Button size="compact-sm" variant="default" disabled={mappedFiles.length === 0} onClick={() => applyAlbumDetails(detail.data.release)}>
              {t('refinement.applyAlbumDetails', { count: mappedFiles.length })}
            </Button>
          </Group>
          <Title order={4} size="h6">
            {t('refinement.mapTracks')}
          </Title>
          <TrackMapping
            key={`${detail.data.release.source}:${detail.data.release.id}:${mappedFiles.map((file) => file.path).join('\n')}`}
            targets={mappedFiles}
            tracks={detail.data.tracks}
            edits={edits}
            onEditsChange={onEditsChange}
          />
        </Stack>
      )}
    </Stack>
  );
}
