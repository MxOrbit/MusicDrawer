import { Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { SelectionSummary } from '../musicArchive/MusicArchiveSettings';
import { archiveTargets, examplePath, pathErrors, type MusicArchiveForm, type Paths } from '../musicArchive/options';
import { OutputSummary } from '../musicArchive/OutputSummary';
import classes from './SourcesPanel.module.css';

export function SourceArchiveSummary({ form, sourceDirectory, onDiscovery }: {
  form: MusicArchiveForm;
  sourceDirectory: string;
  onDiscovery?: boolean;
}) {
  const { t } = useTranslation();
  const { albums, tracks } = form;
  if (!albums.enabled && !tracks.enabled) return <Text size="sm">{t('musicArchive.disabled')}</Text>;

  return (
    <Stack gap={4}>
      <Text size="sm">{t('musicArchive.automationRunScope', { mode: t(`musicArchive.scopeMode.${form.mode}`) })}</Text>
      {form.mode === 'scan' && form.includeTargetExtras && archiveTargets(form, sourceDirectory).length > 0
        ? <Text size="xs">{t('musicArchive.scopeExtras')}</Text> : null}
      {onDiscovery ? <Text size="xs">{t('musicArchive.automationDiscoveryScope')}</Text> : null}
      {albums.enabled ? (
        <div>
          <Text size="sm">
            <strong>{t('musicArchive.albums')}</strong> · {t('musicArchive.albumScope')}
          </Text>
          <OutputSummary rule={albums} />
          <SelectionSummary rule={albums} />
          <ExamplePath rule={albums} />
        </div>
      ) : null}
      {tracks.enabled ? (
        <div>
          <Text size="sm">
            <strong>{t('musicArchive.tracks')}</strong> · {t(!albums.enabled && tracks.includeAlbumTracks ? 'musicArchive.allScope' : 'musicArchive.trackScope')}
          </Text>
          <OutputSummary rule={tracks} />
          <SelectionSummary rule={tracks} />
          <ExamplePath rule={tracks} />
        </div>
      ) : null}
    </Stack>
  );
}

function ExamplePath({ rule }: { rule: Paths }) {
  const { t } = useTranslation();
  const keep = rule.layout === 'keep';
  const example = keep ? examplePath(rule).split('/').at(-1) : examplePath(rule);
  const invalid = Object.values(pathErrors(rule)).some(Boolean);
  return (
    <Text size="xs" c="var(--md-ink-muted)">
      {keep && rule.filename === 'keep' ? t('musicArchive.keepName') : (
        <>
          {t('musicArchive.example')} · {invalid ? t('archive.exampleUnavailable') : (
            <code dir="ltr" translate="no" className={classes.path}>{example}</code>
          )}
        </>
      )}
    </Text>
  );
}
