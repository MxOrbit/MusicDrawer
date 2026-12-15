import { Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { examplePath, pathErrors, type MusicArchiveForm, type Paths } from '../musicArchive/options';
import classes from './SourcesPanel.module.css';

export function SourceArchiveSummary({ form }: { form: MusicArchiveForm }) {
  const { t } = useTranslation();
  const { albums, tracks } = form;
  if (!albums.enabled && !tracks.enabled) return <Text size="sm">{t('musicArchive.disabled')}</Text>;

  return (
    <Stack gap={4}>
      {albums.enabled ? (
        <div>
          <Text size="sm">
            <strong>{t('musicArchive.albums')}</strong> · {t('musicArchive.albumScope')}
            {' · '}{albums.layout === 'keep' ? t('musicArchive.keepFolder') : t('musicArchive.move')}
          </Text>
          <ArchiveOutput rule={albums} extra={albums.layout === 'keep' ? undefined : t(`musicArchive.${albums.releaseMode}`)} />
          {albums.layout !== 'keep' && albums.merge ? <Text size="xs">{t('musicArchive.targetPeers')}</Text> : null}
        </div>
      ) : null}
      {tracks.enabled ? (
        <div>
          <Text size="sm">
            <strong>{t('musicArchive.tracks')}</strong> · {t(!albums.enabled && tracks.includeAlbumTracks ? 'musicArchive.allScope' : 'musicArchive.trackScope')}
            {' · '}{tracks.layout === 'keep' ? t('musicArchive.keepFolder') : t('musicArchive.move')}
          </Text>
          <ArchiveOutput rule={tracks} />
        </div>
      ) : null}
    </Stack>
  );
}

function ArchiveOutput({ rule, extra }: { rule: Paths; extra?: string }) {
  const { t } = useTranslation();
  const keep = rule.layout === 'keep';
  const example = keep ? examplePath(rule).split('/').at(-1) : examplePath(rule);
  const invalid = Object.values(pathErrors(rule)).some(Boolean);
  return (
    <Text size="xs" c="dimmed">
      {keep && rule.filename === 'keep' ? t('musicArchive.keepName') : (
        <>
          {t('musicArchive.example')} · {invalid ? t('archive.exampleUnavailable') : (
            <code dir="ltr" translate="no" className={classes.path}>{example}</code>
          )}
        </>
      )}
      {extra ? <> · {extra}</> : null}
    </Text>
  );
}
