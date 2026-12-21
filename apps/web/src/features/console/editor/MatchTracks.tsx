import { ActionIcon, Alert, Badge, Button, Group, SegmentedControl, Select, Text } from '@mantine/core';
import { IconCheck } from '@tabler/icons-react';
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useFormatters } from '../../../i18n/format';
import {
  confirmAll,
  confirmedMatches,
  duplicateTracks,
  fillInOrder,
  suggestionCount,
  trackEvidence,
  withMatch,
  type LocalTrack,
  type Matches,
  type ReleaseTrack,
} from './matching';
import { releaseUrl, SourceLink } from './SourceLink';
import type { EditorRelease } from './types';
import { VirtualList } from './VirtualList';
import classes from './MatchTracks.module.css';

const ROW_HEIGHT = 76;
const NOT_MATCHED = '';

interface MatchTracksProps {
  release: EditorRelease;
  locals: readonly LocalTrack[];
  tracks: readonly ReleaseTrack[];
  matches: Matches;
  onMatches: (matches: Matches) => void;
}

function baseName(path: string): string {
  return path.slice(path.lastIndexOf('/') + 1);
}

function trackLabel(track: ReleaseTrack): string {
  const position = [track.disc, track.track].filter((part) => part !== null).join('-');
  return position === '' ? track.title : `${position}  ${track.title}`;
}

/** Pairs each selected file with a track of the release. Suggestions count only after the user accepts them. */
export function MatchTracks({ release, locals, tracks, matches, onMatches }: MatchTracksProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const [filter, setFilter] = useState<'all' | 'open'>('all');
  const options = useMemo(
    () => [{ value: NOT_MATCHED, label: t('releaseMatch.notMatched') }, ...tracks.map((track, index) => ({ value: String(index), label: trackLabel(track) }))],
    [tracks, t],
  );
  const duplicates = duplicateTracks(matches);
  const matched = confirmedMatches(matches).length;
  const suggestions = suggestionCount(matches);
  const unusedTracks = tracks.length - new Set(Object.values(matches).map((match) => match.track)).size;
  const shown = useMemo(
    () => (filter === 'all' ? locals : locals.filter((local) => matches[local.id]?.confirmed !== true)),
    [filter, locals, matches],
  );

  return (
    <div className={classes.stack}>
      <div className={classes.toolbar}>
        <p className={classes.summary} role="status">
          {t('releaseMatch.matchedSummary', { matched: format.number(matched), total: format.number(locals.length) })}
        </p>
        <Group gap="xs">
          <SegmentedControl
            size="xs"
            aria-label={t('releaseMatch.filterLabel')}
            value={filter}
            onChange={(value) => setFilter(value as 'all' | 'open')}
            data={[
              { value: 'all', label: t('releaseMatch.showAll') },
              { value: 'open', label: t('releaseMatch.showOpen') },
            ]}
          />
          <Button
            size="compact-sm"
            variant="default"
            disabled={locals.length === Object.keys(matches).length || unusedTracks === 0}
            onClick={() => onMatches(fillInOrder(locals, matches, tracks.length))}
          >
            {t('releaseMatch.fillInOrder')}
          </Button>
        </Group>
      </div>
      {suggestions === 0 ? null : (
        <Alert color="yellow" variant="light" p="xs">
          <Group justify="space-between" gap="xs">
            <span>{t('releaseMatch.suggestionsOpen', { count: suggestions })}</span>
            <Button size="compact-sm" variant="default" onClick={() => onMatches(confirmAll(matches))}>
              {t('releaseMatch.acceptAll')}
            </Button>
          </Group>
        </Alert>
      )}
      {duplicates.size === 0 ? null : (
        <Alert color="red" variant="light" p="xs" role="alert">
          {t('releaseMatch.duplicateAssignments')}
        </Alert>
      )}
      <VirtualList
        items={shown}
        label={t('releaseMatch.matchList')}
        rowHeight={ROW_HEIGHT}
        height="min(30rem, 52vh)"
        getKey={(local) => local.id}
        renderRow={(local) => {
          const match = matches[local.id];
          const remote = match === undefined ? undefined : tracks[match.track];
          const evidence = remote === undefined ? [] : trackEvidence(local, remote);
          const name = baseName(local.path);
          const summary = [local.title, local.track === null ? null : t('releaseMatch.trackNumber', { track: local.track })]
            .filter((part) => !!part)
            .join(' · ');
          return (
            <div className={classes.row}>
              <div className={classes.cell}>
                <Text size="sm" fw={600} truncate title={local.path}>
                  {name}
                </Text>
                <Text size="xs" c="dimmed" truncate>
                  {summary === '' ? t('releaseMatch.noLocalTitle') : summary}
                </Text>
              </div>
              <div className={classes.cell}>
                <Select
                  size="xs"
                  aria-label={t('releaseMatch.trackFor', { name })}
                  data={options}
                  value={match === undefined ? NOT_MATCHED : String(match.track)}
                  onChange={(value) => onMatches(withMatch(matches, local.id, value === null || value === NOT_MATCHED ? null : Number(value)))}
                  allowDeselect={false}
                  searchable
                  error={match !== undefined && duplicates.has(match.track) ? t('releaseMatch.assignedTwice') : undefined}
                />
                {evidence.length === 0 ? null : (
                  <Group gap={4} mt={2}>
                    {evidence.map((item) => (
                      <Badge key={item} size="xs" variant="light" color="green">
                        {t(`releaseMatch.trackEvidence.${item}`)}
                      </Badge>
                    ))}
                  </Group>
                )}
              </div>
              <div className={classes.status}>
                {match && remote && (
                  <SourceLink compact source={release.release.source} title={remote.title}
                    href={release.track_urls?.[match.track] ?? releaseUrl(release.release)} />
                )}
                <Badge size="sm" variant="light" color={match === undefined ? 'gray' : match.confirmed ? 'green' : 'yellow'}>
                  {match === undefined ? t('releaseMatch.statusNone') : match.confirmed ? t('releaseMatch.statusMatched') : t('releaseMatch.statusSuggested')}
                </Badge>
                {match === undefined || match.confirmed ? null : (
                  <ActionIcon
                    variant="subtle"
                    color="green"
                    aria-label={t('releaseMatch.acceptFor', { name })}
                    title={t('releaseMatch.acceptFor', { name })}
                    onClick={() => onMatches({ ...matches, [local.id]: { ...match, confirmed: true } })}
                  >
                    <IconCheck size={16} aria-hidden />
                  </ActionIcon>
                )}
              </div>
            </div>
          );
        }}
      />
    </div>
  );
}
