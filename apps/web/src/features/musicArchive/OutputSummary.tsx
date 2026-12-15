import { Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { useFolderLabel } from '../shell/labels';
import { effectiveConflict, effectiveReleaseMode, hasAdditionalDirectory, type AlbumPaths, type OutputMode, type Paths } from './options';

export const outputLabels = {
  move: 'musicArchive.outputMove',
  copy: 'musicArchive.outputCopy',
  link: 'musicArchive.outputLink',
} as const satisfies Record<OutputMode, string>;

export const conflictLabels = {
  skip: 'musicArchive.conflictSkip',
  keep_both: 'musicArchive.conflictKeepBoth',
} as const;

export const releaseLabels = {
  first: 'musicArchive.releaseFirst',
  copy: 'musicArchive.releaseCopy',
  link: 'musicArchive.releaseLink',
} as const;

export function OutputEffects({ rule }: { rule: Paths | AlbumPaths }) {
  const { t } = useTranslation();
  const folder = useFolderLabel();
  if (rule.layout === 'keep') return null;
  const album = 'releaseMode' in rule ? rule : null;
  const release = album ? effectiveReleaseMode(album) : null;
  return (
    <>
      {release !== null ? <Text size="xs" c="var(--md-ink-muted)">{t('groupAlbums.releaseMode')} · {t(releaseLabels[release])}</Text> : null}
      {album && hasAdditionalDirectory(album) && album.additional !== null ? (
        <Text size="xs" c="var(--md-ink-muted)">{t('detail.additionalFolder')} · <bdi>{folder(album.additional)}</bdi></Text>
      ) : null}
      {rule.output === 'copy' || release === 'copy' ? <Text size="xs">{t('musicArchive.copyRisk')}</Text> : null}
      {rule.output === 'link' || release === 'link' ? <Text size="xs">{t('musicArchive.linkRisk')}</Text> : null}
    </>
  );
}

export function OutputSummary({ rule }: { rule: Paths | AlbumPaths }) {
  const { t } = useTranslation();
  const folder = useFolderLabel();
  if (rule.layout === 'keep') return <Text size="xs">{t('musicArchive.inPlaceOutput')}</Text>;
  return (
    <>
      <Text size="xs">
        <strong>{t(outputLabels[rule.output])}</strong> · {t('detail.destination')} · <bdi>{folder(rule.destination)}</bdi>
      </Text>
      <Text size="xs" c="var(--md-ink-muted)">{t('musicArchive.outputConflict')} · {t(conflictLabels[effectiveConflict(rule)])}</Text>
      <OutputEffects rule={rule} />
    </>
  );
}
