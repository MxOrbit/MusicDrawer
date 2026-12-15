import { useTranslation } from 'react-i18next';
import type { MusicArchiveOptions } from '../../api/types';
import { catalogName } from '../tagging/catalogs';
import { chosenCatalogs, folderTemplate, supportsLookup, toMusicArchiveForm, type AlbumPaths, type Paths } from './options';
import classes from './MusicArchiveFields.module.css';

function AlbumSettings({ rule }: { rule: AlbumPaths }) {
  const { t } = useTranslation();
  const disc = rule.discMode === 'auto' ? t('musicArchive.discAuto') : rule.discMode === 'flat'
    ? t('musicArchive.discFlat') : rule.discTemplate;
  return (
    <>
      <div>{t('musicArchive.disc')} · {disc}</div>
      {rule.discMode === 'custom' ? <div>{t('musicArchive.discMissing')} · {rule.fallbackDisc ?? t('musicArchive.skip')}</div> : null}
      <div>{t(rule.merge ? 'musicArchive.merge' : 'musicArchive.separate')}</div>
      {rule.merge ? <div>{t('fileOrganization.attachmentPolicy')} · {t(`fileOrganization.policy.${rule.attachments}`)}</div> : null}
      <div>{t(`groupAlbums.releaseModeDescriptions.${rule.releaseMode}`)}</div>
      {rule.releaseMode === 'link' && rule.additional !== null ? (
        <div>{t('detail.additionalFolder')} · {rule.additional === '' ? t('directoryPicker.root') : `/${rule.additional}`}</div>
      ) : null}
      {supportsLookup(rule) ? (
        <>
          <div>
            {t('archiveAlbums.lookupReleaseDate')} · {rule.lookup
              ? chosenCatalogs(rule).map((source) => catalogName(t, source)).join(' → ') : t('folderAutomation.disabled')}
          </div>
          {rule.lookup ? (
            <>
              <div>{t('detail.matchMode')} · <span>{t(`tagging.matchModes.${rule.matchMode}`)}</span></div>
              <div>{t('sourceCache.prefer')} · <span>{t(rule.preferCache ? 'sourceCache.enabled' : 'sourceCache.bypassed')}</span></div>
            </>
          ) : null}
        </>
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
          {keep ? <div>{t('musicArchive.keepFolder')}</div> : (
            <>
              <div>{t('detail.destination')} · {rule.destination === '' ? t('directoryPicker.root') : `/${rule.destination}`}</div>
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

export function MusicArchiveSettings({ options }: { options: MusicArchiveOptions }) {
  const { t } = useTranslation();
  const { albums, tracks } = toMusicArchiveForm(options);
  return (
    <>
      <RuleSettings rule={albums} scope={t('musicArchive.albumScope')} />
      <RuleSettings rule={tracks} scope={t(!albums.enabled && tracks.includeAlbumTracks ? 'musicArchive.allScope' : 'musicArchive.trackScope')} />
    </>
  );
}
