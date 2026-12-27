import { Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { useFolderLabel } from '../shell/labels';
import { effectiveConflict, hasAdditionalDirectory, unitSelection, type AlbumPaths, type MusicArchiveForm, type Paths } from './options';
import { conflictLabels, outputLabels } from './OutputSummary';
import classes from './MusicArchiveFields.module.css';

export function useRuleSummary(rule: Paths | AlbumPaths) {
  const { t } = useTranslation();
  const folder = useFolderLabel();
  if (rule.layout === 'keep') {
    const filename = rule.filename === 'keep' ? t('musicArchive.keepName')
      : rule.filename === 'custom' ? rule.customName : rule.filename;
    return `${t('musicArchive.keepFolder')} · ${filename}`;
  }

  const { strategy, disposition, directory } = unitSelection(rule);
  const parts = [
    `${t(outputLabels[rule.output])} → \u2068${folder(rule.destination)}\u2069`,
    `${t('musicArchive.sameName')}: ${t(conflictLabels[effectiveConflict(rule)])}`,
  ];
  if ('discMode' in rule) {
    parts.push(t(rule.merge ? 'musicArchive.merge' : 'musicArchive.separate'));
    if (strategy === 'merge' && rule.unifyAlbumMetadata) {
      parts.push(`${t('musicArchive.selection.unify')}: ${t(`musicArchive.selection.preference.${rule.albumMetadataPreference}`)}`);
    }
    if (hasAdditionalDirectory(rule) && rule.additional !== null) {
      parts.push(`${t('detail.additionalFolder')}: \u2068${folder(rule.additional)}\u2069`);
    }
  }
  parts.push(t(`musicArchive.selection.strategy.${strategy}`));
  if (strategy !== 'independent' && rule.output === 'move') {
    const target = directory === null ? '' : ` → \u2068${folder(directory)}\u2069`;
    parts.push(`${t('musicArchive.selection.dispositionLabel')}: ${t(`musicArchive.selection.disposition.${disposition}`)}${target}`);
  }
  return parts.join(' · ');
}

export function ArchiveSummary({ value }: { value: MusicArchiveForm }) {
  const { t } = useTranslation();
  const albums = useRuleSummary(value.albums);
  const tracks = useRuleSummary(value.tracks);
  if (!value.albums.enabled && !value.tracks.enabled) return null;
  const trackLabel = value.albums.enabled ? t('musicArchive.tracks')
    : t(value.tracks.includeAlbumTracks ? 'musicArchive.allScope' : 'musicArchive.trackScope');
  return (
    <div className={classes.footerSummary}>
      {value.albums.enabled && <Text size="xs"><strong>{t('musicArchive.albums')}</strong> · {albums}</Text>}
      {value.tracks.enabled && <Text size="xs"><strong>{trackLabel}</strong> · {tracks}</Text>}
    </div>
  );
}
