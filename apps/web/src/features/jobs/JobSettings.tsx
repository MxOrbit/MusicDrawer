import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { cleanupCategories, DEFAULT_GRACE_HOURS } from '../cleanup/options';
import { FileEventSummary } from '../listeners/ListenerPage';
import { MusicArchiveSettings } from '../musicArchive/MusicArchiveSettings';
import { ScheduleDescription } from '../sources/ScheduleDescription';
import { catalogName } from '../tagging/catalogs';
import classes from './JobSettings.module.css';
import { JobOriginText } from './JobRunStatus';
import { jobScopeLabel, selectedTagFieldLabel } from './labels';

/** The settings the job was submitted with. */
export function JobSettings({ job }: { job: Job }) {
  const { t, i18n } = useTranslation();
  const format = useFormatters();
  const origin = job.origin;
  const tagging = job.tagging;
  const formatList = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language);
  const archive = job.kind === 'archive_music' ? job.archive_music : null;
  const autoClean = job.cleanup_scan?.auto_clean ?? [];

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
    {origin ? (
      <div>
        <dt>{t('folderAutomation.grace')}</dt>
        <dd>{format.number(origin.grace_seconds)}</dd>
      </div>
    ) : null}
    {origin?.file_event ? (
      <div>
        <dt>{t('origin.trigger.filesystem')}</dt>
        <dd>
          {t('listenerDetail.trigger', { id: origin.trigger_id })} · {t('listenerDetail.matches', { total: origin.file_event.count })}
          <FileEventSummary job={job} detailed />
        </dd>
      </div>
    ) : null}
    {origin?.schedule ? (
      <div>
        <dt>{t('plans.schedules')}</dt>
        <dd>
          <ScheduleDescription schedule={origin.schedule} />
          {origin.tick != null ? ` · ${format.dateTime(origin.tick)}` : null}
        </dd>
      </div>
    ) : null}
    {origin?.rule_name ? (
      <div>
        <dt>{t('rules.title')}</dt>
        <dd>{origin.rule_name} · {t('rules.version', { version: origin.rule_version })}</dd>
      </div>
    ) : null}
    {origin && job.kind === 'tag' ? (
      <div>
        <dt>{t('plans.mode')}</dt>
        <dd>{t(`plans.modes.${origin.mode}`)}</dd>
      </div>
    ) : null}
    {origin && (origin.ignore.length > 0 || origin.excluded_directories.length > 0) ? (
      <div>
        <dt>{t('folderAutomation.ignore')}</dt>
        <dd className={classes.path}>{formatList.format([...origin.ignore, ...origin.excluded_directories.map((path) => `/${path}`)])}</dd>
      </div>
    ) : null}
    {archive ? (
      <>
        <MusicArchiveSettings options={archive} sourceDirectory={job.selected_count == null ? job.directory : undefined} />
        <div>
          <dt>{t('fileOrganization.updateCue')}</dt>
          <dd>{t(archive.update_cue === false ? 'fileOrganization.cueOff' : 'fileOrganization.cueOn')}</dd>
        </div>
      </>
    ) : null}
    {job.kind === 'find_duplicates' ? (
      <div>
        <dt>{t('detail.matching')}</dt>
        <dd>{job.duplicates?.include_weak ? t('detail.matchingWeak') : t('detail.matchingStrict')}</dd>
      </div>
    ) : null}
    {job.kind === 'cleanup_scan' ? (
      <>
        <div>
          <dt>{t('cleanup.scanCategories')}</dt>
          <dd>{formatList.format(cleanupCategories(job.cleanup_scan?.categories).map((category) => t(`cleanup.category.${category}`)))}</dd>
        </div>
        {autoClean.length > 0 ? (
          <div>
            <dt>{t('cleanup.automaticStage')}</dt>
            <dd>{formatList.format(autoClean.map((category) => t(`cleanup.category.${category}`)))}</dd>
          </div>
        ) : null}
        {autoClean.length > 0 ? (
          <div>
            <dt>{t('cleanup.graceHours')}</dt>
            <dd>{job.cleanup_scan?.grace_hours ?? DEFAULT_GRACE_HOURS}</dd>
          </div>
        ) : null}
        {job.cleanup_scan?.force_invalid_symlinks ? (
          <div>
            <dt>{t('cleanup.forceInvalidSymlinks')}</dt>
            <dd>{t('cleanup.forceInvalidSymlinksWarning')}</dd>
          </div>
        ) : null}
      </>
    ) : null}
    {job.kind === 'tag' && tagging ? (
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
        <div>
          <dt>{t('sourceCache.prefer')}</dt>
          <dd>{t(tagging.prefer_cache === false ? 'sourceCache.bypassed' : 'sourceCache.enabled')}</dd>
        </div>
      </>
    ) : null}
  </dl>
  );
}
