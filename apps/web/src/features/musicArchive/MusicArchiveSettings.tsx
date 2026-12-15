import { Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { MusicArchiveOptions } from '../../api/types';
import { useFolderLabel } from '../shell/labels';
import { catalogName } from '../tagging/catalogs';
import {
  affectsDestinationPeers, albumLookupEnabled, archiveTargets, chosenCatalogs, effectiveMatchMode, folderTemplate,
  supportsNamingLookup, toMusicArchiveForm, type AlbumPaths, type Paths,
} from './options';
import { OutputSummary } from './OutputSummary';
import classes from './MusicArchiveFields.module.css';

function AlbumSettings({ rule }: { rule: AlbumPaths }) {
  const { t } = useTranslation();
  const disc = rule.discMode === 'auto' ? t('musicArchive.discAuto') : rule.discMode === 'flat'
    ? t('musicArchive.discFlat') : rule.discTemplate;
  const online = albumLookupEnabled(rule);
  const namingLookup = supportsNamingLookup(rule);
  return (
    <>
      <div>{t('musicArchive.disc')} · {disc}</div>
      {rule.discMode === 'custom' ? <div>{t('musicArchive.discMissing')} · {rule.fallbackDisc ?? t('musicArchive.skip')}</div> : null}
      <div>{t(rule.merge ? 'musicArchive.merge' : 'musicArchive.separate')}</div>
      {affectsDestinationPeers(rule) ? <div>{t('fileOrganization.attachmentPolicy')} · {t(`fileOrganization.policy.${rule.attachments}`)}</div> : null}
      {namingLookup || online ? (
        <>
          <div>
            {t(namingLookup ? 'archiveAlbums.lookupReleaseDate' : 'musicArchive.online')} · {online
              ? chosenCatalogs(rule).map((source) => catalogName(t, source)).join(' → ') : t('folderAutomation.disabled')}
          </div>
          {online ? (
            <>
              <div>{t('detail.matchMode')} · <span>{t(`tagging.matchModes.${effectiveMatchMode(rule)}`)}</span></div>
              <div>{t('sourceCache.prefer')} · <span>{t(rule.preferCache ? 'sourceCache.enabled' : 'sourceCache.bypassed')}</span></div>
            </>
          ) : null}
        </>
      ) : null}
    </>
  );
}

export function SelectionSummary({ rule }: { rule: Paths | AlbumPaths }) {
  const { t } = useTranslation();
  const folder = useFolderLabel();
  if (!rule.enabled || rule.layout === 'keep') return null;
  const { strategy, disposition, directory } = rule.unitSelection;
  const album = 'unifyAlbumMetadata' in rule ? rule : null;
  return (
    <>
      <Text size="xs">{t(`musicArchive.selection.strategy.${strategy}`)}</Text>
      {strategy !== 'independent' && rule.output === 'move' ? (
        <Text size="xs">
          {t('musicArchive.selection.dispositionLabel')} · {t(`musicArchive.selection.disposition.${disposition}`)}
          {disposition === 'move_to_directory' && directory !== null ? <> · <bdi>{folder(directory)}</bdi></> : null}
        </Text>
      ) : null}
      {album?.unifyAlbumMetadata ? (
        <Text size="xs">{t('musicArchive.selection.unify')} · {t(`musicArchive.selection.preference.${album.albumMetadataPreference}`)}</Text>
      ) : null}
    </>
  );
}

function RuleSettings({ rule, scope }: { rule: Paths | AlbumPaths; scope: string }) {
  const { t } = useTranslation();
  const album = 'discMode' in rule;
  const keep = rule.layout === 'keep';
  const filename = rule.filename === 'custom' ? rule.customName : rule.filename;
  return (
    <div className={classes.settings}>
      <dt>{t(album ? 'musicArchive.albums' : 'musicArchive.tracks')}</dt>
      {!rule.enabled ? <dd>{t('folderAutomation.disabled')}</dd> : (
        <dd>
          <strong>{scope}</strong>
          <OutputSummary rule={rule} />
          <SelectionSummary rule={rule} />
          {keep ? null : (
            <>
              <div>{t('musicArchive.folder')} · {folderTemplate(rule) || t('detail.archiveFoldersNone')}</div>
              {rule.layout === 'custom' ? <div>{t('musicArchive.folderMissing')} · {rule.fallbackFolder ?? t('musicArchive.skip')}</div> : null}
            </>
          )}
          <div>{t('musicArchive.name')} · {rule.filename === 'keep' ? t('musicArchive.keepName') : filename}</div>
          {rule.filename === 'custom' ? (
            <div>{t('musicArchive.nameMissing')} · {t(keep || rule.skipMissingName ? 'musicArchive.skip' : 'musicArchive.nameFallback')}</div>
          ) : null}
          {album && !keep ? <AlbumSettings rule={rule} /> : null}
        </dd>
      )}
    </div>
  );
}

export function MusicArchiveSettings({ options, sourceDirectory, discovery }: {
  options: MusicArchiveOptions;
  sourceDirectory?: string;
  discovery: boolean;
}) {
  const { t } = useTranslation();
  const form = toMusicArchiveForm(options);
  const { albums, tracks } = form;
  const mode = discovery ? 'database' : form.mode;
  const includesExtras = sourceDirectory !== undefined && mode === 'scan' && form.includeTargetExtras
    && archiveTargets(form, sourceDirectory).length > 0;
  return (
    <>
      {sourceDirectory === undefined ? null : (
        <div>
          <dt>{t('musicArchive.scopeLabel')}</dt>
          <dd>{t(`musicArchive.scopeMode.${mode}`)}</dd>
          {includesExtras ? <dd>{t('musicArchive.scopeExtras')}</dd> : null}
        </div>
      )}
      <RuleSettings rule={albums} scope={t('musicArchive.albumScope')} />
      <RuleSettings rule={tracks} scope={t(!albums.enabled && tracks.includeAlbumTracks ? 'musicArchive.allScope' : 'musicArchive.trackScope')} />
    </>
  );
}
