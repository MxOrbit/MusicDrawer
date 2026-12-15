import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { DEFAULT_ALBUM_FOLDER_TEMPLATE, archiveCatalogs, needsCatalogs, supportsAlbumLookup, toArchiveAlbumsForm } from '../albumArchive/options';
import { DEFAULT_ARCHIVE_FOLDER_TEMPLATE } from '../archive/options';
import { MusicArchiveSettings } from '../musicArchive/MusicArchiveSettings';
import { catalogName } from '../tagging/catalogs';
import { normalizeTagging } from '../tagging/options';
import classes from './JobSettings.module.css';
import { JobOriginText } from './JobRunStatus';
import { jobScopeLabel, selectedTagFieldLabel } from './labels';

const RELEASE_MODE_LABELS = {
  first: 'detail.otherReleasesFirst',
  link: 'detail.otherReleasesLinked',
  copy: 'detail.otherReleasesCopied',
} as const;

/** The settings the job was submitted with. */
export function JobSettings({ job }: { job: Job }) {
  const { t, i18n } = useTranslation();
  const format = useFormatters();
  const batch = job.watch_batch;
  const tagging = normalizeTagging(job.tagging);
  const formatList = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language);
  const albumFolders = job.kind === 'archive_albums' && job.archive_albums ? toArchiveAlbumsForm(job.archive_albums) : null;
  const albumLookup = albumFolders !== null && needsCatalogs(albumFolders) ? albumFolders : null;
  const fileOptions = job.kind === 'rename' ? job.options
    : job.kind === 'archive_tracks' ? job.archive
    : job.kind === 'group_albums' ? job.group_albums
    : job.kind === 'archive_music' ? job.archive_music
    : job.kind === 'archive_albums' ? job.archive_albums : undefined;
  const albumOptions = job.kind === 'group_albums' ? job.group_albums
    : job.kind === 'archive_albums' ? job.archive_albums : undefined;
  const preferCache = job.kind === 'tag' ? tagging.prefer_cache ?? true
    : albumLookup?.preferCache;

  return (
  <dl className={classes.facts}>
    <div>
      <dt>{t(job.selected_count != null ? 'musicArchive.selectedScope' : 'detail.folder')}</dt>
      <dd className={classes.path}>{jobScopeLabel(t, job)}</dd>
    </div>
    <div>
      <dt>{t('detail.startedBy')}</dt>
      <dd><JobOriginText job={job} /></dd>
    </div>
    {batch ? (
      <div>
        <dt>{t('trigger.watch')}</dt>
        <dd>{t('queue.watchWindow', {
          first: format.dateTime(batch.first_event_at),
          last: format.dateTime(batch.last_event_at),
          count: batch.file_count,
        })}</dd>
      </div>
    ) : null}
    {job.kind === 'archive_music' && job.archive_music ? <MusicArchiveSettings options={job.archive_music} /> : null}
    {job.kind === 'rename' ? (
      <>
        <div>
          <dt>{t('detail.withAlbum')}</dt>
          <dd className={classes.path}>{job.options.album_template}</dd>
        </div>
        <div>
          <dt>{t('detail.withoutAlbum')}</dt>
          <dd className={classes.path}>{job.options.loose_template}</dd>
        </div>
      </>
    ) : null}
    {job.kind === 'archive_tracks' && job.archive ? (
      <>
        <div>
          <dt>{t('detail.destination')}</dt>
          <dd className={classes.path}>
            {job.archive.destination === '' ? t('directoryPicker.root') : `/${job.archive.destination}`}
          </dd>
        </div>
        <div>
          <dt>{t('detail.archiveFolders')}</dt>
          <dd className={classes.path}>
            {job.archive.directory_template === ''
              ? t('detail.archiveFoldersNone')
              : (job.archive.directory_template ?? DEFAULT_ARCHIVE_FOLDER_TEMPLATE)}
          </dd>
        </div>
        <div>
          <dt>{t('detail.archiveNames')}</dt>
          <dd className={classes.path}>{job.archive.filename_template ?? t('detail.archiveNamesKept')}</dd>
        </div>
        <div>
          <dt>{t('detail.albumTracks')}</dt>
          <dd>{job.archive.include_album_tracks ? t('detail.albumTracksIncluded') : t('detail.albumTracksLeftOut')}</dd>
        </div>
      </>
    ) : null}
    {job.kind === 'group_albums' && job.group_albums ? (
      <>
        <div>
          <dt>{t('detail.destination')}</dt>
          <dd className={classes.path}>
            {job.group_albums.destination === '' ? t('directoryPicker.root') : `/${job.group_albums.destination}`}
          </dd>
        </div>
        <div>
          <dt>{t('detail.otherReleases')}</dt>
          <dd>{t(RELEASE_MODE_LABELS[job.group_albums.release_mode ?? 'first'])}</dd>
        </div>
        {job.group_albums.additional_directory === null || job.group_albums.additional_directory === undefined ? null : (
          <div>
            <dt>{t('detail.additionalFolder')}</dt>
            <dd className={classes.path}>
              {job.group_albums.additional_directory === ''
                ? t('directoryPicker.root')
                : `/${job.group_albums.additional_directory}`}
            </dd>
          </div>
        )}
      </>
    ) : null}
    {job.kind === 'archive_albums' && job.archive_albums ? (
      <>
        <div>
          <dt>{t('detail.destination')}</dt>
          <dd className={classes.path}>
            {job.archive_albums.destination === '' ? t('directoryPicker.root') : `/${job.archive_albums.destination}`}
          </dd>
        </div>
        <div>
          <dt>{t('detail.albumFolders')}</dt>
          <dd className={classes.path}>{job.archive_albums.directory_template ?? DEFAULT_ALBUM_FOLDER_TEMPLATE}</dd>
        </div>
        {albumFolders !== null && supportsAlbumLookup(albumFolders) ? (
          <div>
            <dt>{t('archiveAlbums.lookupReleaseDate')}</dt>
            <dd>
              {albumLookup !== null
                ? formatList.format(archiveCatalogs(albumLookup).map((catalog) => catalogName(t, catalog)))
                : t('folderAutomation.disabled')}
            </dd>
          </div>
        ) : null}
        {albumLookup === null ? null : (
          <div>
            <dt>{t('detail.matchMode')}</dt>
            <dd>{t(`tagging.matchModes.${albumLookup.matchMode}`)}</dd>
          </div>
        )}
      </>
    ) : null}
    {fileOptions ? (
      <div>
        <dt>{t('fileOrganization.updateCue')}</dt>
        <dd>{t(fileOptions.update_cue === false ? 'fileOrganization.cueOff' : 'fileOrganization.cueOn')}</dd>
      </div>
    ) : null}
    {albumOptions ? (
      <div>
        <dt>{t('fileOrganization.attachmentPolicy')}</dt>
        <dd>{t(`fileOrganization.policy.${albumOptions.attachment_policy ?? 'best'}`)}</dd>
      </div>
    ) : null}
    {job.kind === 'find_duplicates' ? (
      <div>
        <dt>{t('detail.matching')}</dt>
        <dd>{job.duplicates?.include_weak ? t('detail.matchingWeak') : t('detail.matchingStrict')}</dd>
      </div>
    ) : null}
    {job.kind === 'tag' ? (
      <>
        <div>
          <dt>{t('jobControl.sourceOrder')}</dt>
          <dd>{formatList.format(tagging.catalogs.map((catalog) => catalogName(t, catalog)))}</dd>
        </div>
        <div>
          <dt>{t('jobControl.selectedFields')}</dt>
          <dd>{formatList.format(tagging.fields.map((field) => selectedTagFieldLabel(t, field)))}</dd>
        </div>
        <div>
          <dt>{t('detail.matchMode')}</dt>
          <dd>{t(`tagging.matchModes.${tagging.match_mode}`)}</dd>
        </div>
        <div>
          <dt>{t('detail.existingTags')}</dt>
          <dd>{tagging.overwrite ? t('detail.overwritten') : t('detail.fillMissing')}</dd>
        </div>
      </>
    ) : null}
    {preferCache === undefined ? null : (
      <div>
        <dt>{t('sourceCache.prefer')}</dt>
        <dd>{t(preferCache ? 'sourceCache.enabled' : 'sourceCache.bypassed')}</dd>
      </div>
    )}
  </dl>
  );
}
