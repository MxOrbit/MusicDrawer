import { Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { JobFileDetails } from '../../api/types';
import classes from './MusicArchiveFields.module.css';

const rejectionLabels: Readonly<Record<string, string>> = {
  unverified_release: 'musicArchive.comparison.rejectedReason.unverified_release',
  unverified_audio: 'musicArchive.comparison.rejectedReason.unverified_audio',
  different_release: 'musicArchive.comparison.rejectedReason.different_release',
  track_identity: 'musicArchive.comparison.rejectedReason.track_identity',
  fingerprint_unavailable: 'musicArchive.comparison.rejectedReason.fingerprint_unavailable',
  different_audio: 'musicArchive.comparison.rejectedReason.different_audio',
};

const differenceLabels: Readonly<Record<string, string>> = {
  tags: 'musicArchive.comparison.unappliedDifference.tags',
  lyrics: 'musicArchive.comparison.unappliedDifference.lyrics',
  cover: 'musicArchive.comparison.unappliedDifference.cover',
};

function comparisonLabel(labels: Readonly<Record<string, string>>, code: string) {
  return (Object.hasOwn(labels, code) ? labels[code] : undefined) ?? 'musicArchive.comparison.detailsUnavailable';
}

function ComparisonList({ title, rows }: { title: string; rows: { path: string; label: string; code: string }[] }) {
  if (rows.length === 0) return null;
  return (
    <div>
      <Text component="h4" size="sm" fw={600} m={0}>{title}</Text>
      <ul>
        {rows.map(({ path, label, code }) => (
          <li key={`${path}\0${code}`}>
            <bdi translate="no">{`/${path}`}</bdi> · <span>{label}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}

export function ArchiveSelectionDetails({ selection }: { selection: NonNullable<JobFileDetails['archive_selection']> }) {
  const { t } = useTranslation();
  const contributions = Object.entries(selection.contributions ?? {});
  function assetLabel(asset: string) {
    if (asset === 'cover') return t('files.cover');
    const [kind, format, detail] = asset.split('/');
    if (kind === 'embedded_lyrics') {
      return [t('refinement.fields.lyrics'), format === 'und' ? null : format, detail].filter(Boolean).join(' · ');
    }
    if (kind === 'sidecar') return [t('fileOrganization.attachments'), format].filter(Boolean).join(' · ');
    return t(`refinement.fields.${asset}`, { defaultValue: asset });
  }
  return (
    <Stack gap="xs" component="section" aria-label={t('musicArchive.comparison.title')} className={classes.comparison}>
      <Text component="h3" size="sm" fw={600} m={0}>{t('musicArchive.comparison.title')}</Text>
      <dl>
        <div>
          <dt>{t('musicArchive.comparison.winner')}</dt>
          <dd dir="auto" translate="no">{`/${selection.winner}`}</dd>
        </div>
        {selection.quality == null ? null : (
          <div>
            <dt>{t('musicArchive.comparison.quality')}</dt>
            <dd>{t(`duplicates.recommendationReason.${selection.quality}`)}</dd>
          </div>
        )}
      </dl>
      <ComparisonList title={t('musicArchive.comparison.candidates')}
        rows={selection.candidates.map(({ path, evidence }) => ({
          path, code: evidence, label: t(`duplicates.evidence.${evidence}`),
        }))} />
      <ComparisonList title={t('musicArchive.comparison.rejected')}
        rows={(selection.rejected ?? []).map(({ path, reason }) => ({
          path, code: reason, label: t(comparisonLabel(rejectionLabels, reason)),
        }))} />
      <ComparisonList title={t('musicArchive.comparison.unapplied')}
        rows={(selection.unapplied ?? []).map(({ path, difference }) => ({
          path, code: difference, label: t(comparisonLabel(differenceLabels, difference)),
        }))} />
      {selection.fingerprint_unavailable ? <Text size="xs">{t('musicArchive.comparison.fingerprintFallback')}</Text> : null}
      {contributions.length > 0 ? (
        <div>
          <Text component="h4" size="sm" fw={600} mb={4}>{t('musicArchive.comparison.contributions')}</Text>
          <dl>
            {contributions.map(([asset, source]) => (
              <div key={asset}>
                <dt>{assetLabel(asset)}</dt>
                <dd dir="auto" translate="no">{source}</dd>
              </div>
            ))}
          </dl>
        </div>
      ) : null}
    </Stack>
  );
}
