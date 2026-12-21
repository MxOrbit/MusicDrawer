import { Alert, Button, Loader, Stepper, Switch } from '@mantine/core';
import { useMutation } from '@tanstack/react-query';
import { useEffect, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { JobPreferenceScope } from '../../../api/types';
import { useFormatters } from '../../../i18n/format';
import { useJobConfiguration } from '../../jobs/jobConfiguration';
import { ChooseFields } from './ChooseFields';
import { EditorFooter } from './EditorFooter';
import { ErrorNote } from './ErrorNote';
import { editorErrorCode } from './errors';
import { FindRelease } from './FindRelease';
import {
  confirmedMatches,
  duplicateTracks,
  localAlbum,
  localTrack,
  releaseTrack,
  suggestionCount,
  suggestMatches,
  type Matches,
} from './matching';
import { MatchTracks } from './MatchTracks';
import { editableRecords, useEditorApi, useEditorRelease, useFileRecords } from './queries';
import { providedFields } from './reach';
import { ReviewSummary } from './ReviewSummary';
import { RELEASE_COMMON_FIELDS } from './fields';
import type { EditField, EditorCallbacks, Job, RefinementPreview, ReleaseScope, ReleaseSummary, SelectionScope } from './types';
import layout from './Layout.module.css';
import classes from './ReleaseMatchPanel.module.css';

interface ReleaseMatchPanelProps extends EditorCallbacks {
  fileIds: readonly string[];
  scope?: SelectionScope;
}

interface Review {
  scope: ReleaseScope;
  fileCount: number;
  preview: RefinementPreview;
}

const STEP_FIND = 0;
const STEP_MATCH = 1;
const STEP_FIELDS = 2;

/**
 * Applies one release to the selected files in three steps. The two apply buttons set the scope of the
 * edit explicitly: the files matched to a release track, or all selected files. The server counts the
 * result for review, and the user starts the job from there.
 */
export function ReleaseMatchPanel({ fileIds, scope, onJobCreated, onViewJob, onDirtyChange, footerHost }: ReleaseMatchPanelProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const api = useEditorApi();
  const [{ ids, preferenceScope }] = useState(() => {
    const ids = [...new Set(fileIds)];
    const preferenceScope: JobPreferenceScope | null =
      ids.length === 0 ? null : { kind: 'refine', selection: { mode: 'files', ids } };
    return { ids, preferenceScope };
  });
  const { config, pending: configurationPending, error: configurationError, remember, setRemember } = useJobConfiguration(preferenceScope);
  const lookup = useFileRecords(ids);
  const [step, setStep] = useState(STEP_FIND);
  const [chosen, setChosen] = useState<ReleaseSummary | null>(null);
  const [cacheOverride, setCacheOverride] = useState<boolean | null>(null);
  const [releaseAttempt, setReleaseAttempt] = useState(0);
  const [matches, setMatches] = useState<Matches>({});
  const [explicitFields, setExplicitFields] = useState<ReadonlySet<EditField> | null>(null);
  const [review, setReview] = useState<Review | null>(null);
  const [started, setStarted] = useState<Job | null>(null);

  const preferCache = cacheOverride ?? (config?.kind === 'refine' ? config.prefer_cache : true);
  // Wait for the saved choice before fetching details unless the user has already picked a value.
  const canFetchRelease = !configurationPending || cacheOverride !== null;
  const releaseQuery = useEditorRelease(chosen?.source ?? null, canFetchRelease ? chosen?.id ?? null : null, preferCache, releaseAttempt);
  const release = releaseQuery.data;
  const records = useMemo(() => editableRecords(lookup.records), [lookup.records]);
  const locals = useMemo(() => records.map(localTrack), [records]);
  const tracks = useMemo(() => (release === undefined ? [] : release.tracks.map(releaseTrack)), [release]);
  const album = useMemo(() => localAlbum(records), [records]);
  const unavailable = scope?.unavailable ?? (lookup.done ? ids.length - records.length : 0);

  const releaseKey = release === undefined || chosen === null ? null : `${chosen.source}:${chosen.id}:${release.revision}`;
  useEffect(() => {
    if (release === undefined || !lookup.done) {
      return;
    }
    setMatches(suggestMatches(locals, release.tracks.map(releaseTrack)));
    setExplicitFields(null);
    setReview(null);
    // Propose pairings when a new detail attempt completes, then let the user edit them.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [releaseKey, releaseAttempt, lookup.done]);

  const provided = useMemo(() => (release === undefined ? { common: [], track: [] } : providedFields(release, matches)), [release, matches]);
  const checked = useMemo(
    () => new Set<EditField>(explicitFields ?? provided.common),
    [explicitFields, provided.common],
  );
  const fields = [...provided.common, ...provided.track].filter((field) => checked.has(field));
  const matchedIds = confirmedMatches(matches).map(([id]) => id);
  const matchedCount = matchedIds.length;
  const unmatchedCount = records.length - matchedCount;
  const pendingSuggestions = suggestionCount(matches);
  const duplicates = duplicateTracks(matches);
  const hasCommonField = fields.some((field) => RELEASE_COMMON_FIELDS.includes(field));

  const dirty = started === null && chosen !== null;
  useEffect(() => onDirtyChange?.(dirty), [dirty, onDirtyChange]);

  const prepare = useMutation({
    mutationFn: async (applyScope: ReleaseScope): Promise<Review> => {
      const target = applyScope === 'matched' ? matchedIds : records.map((record) => record.id);
      const preview = await api.previewRefinement({
        kind: 'release',
        file_ids: target,
        release: { source: (chosen as ReleaseSummary).source, id: (chosen as ReleaseSummary).id, revision: (release as { revision: string }).revision },
        matches: confirmedMatches(matches).map(([file_id, track_index]) => ({ file_id, track_index })),
        scope: applyScope,
        fields,
        prefer_cache: preferCache,
      });
      return { scope: applyScope, fileCount: target.length, preview };
    },
    onSuccess: setReview,
  });

  const start = useMutation({
    mutationFn: ({ confirmationId, rememberConfiguration }: { confirmationId: string; rememberConfiguration: boolean }) =>
      api.confirmRefinement(confirmationId, rememberConfiguration),
    onSuccess: (job) => {
      setStarted(job);
      onJobCreated(job);
    },
  });

  function reloadRelease() {
    prepare.reset();
    start.reset();
    setMatches({});
    setExplicitFields(null);
    setReview(null);
    setStep(STEP_FIND);
    setReleaseAttempt((attempt) => attempt + 1);
  }

  function toggleField(field: EditField, on: boolean) {
    const next = new Set(checked);
    if (on) next.add(field);
    else next.delete(field);
    setExplicitFields(next);
  }

  const scopeLine = [
    t('editorCommon.fileCount', { count: ids.length }),
    ...(scope !== undefined && scope.hidden > 0 ? [t('bulkEdit.scopeHidden', { count: scope.hidden })] : []),
    ...(unavailable > 0 ? [t('bulkEdit.scopeUnavailable', { count: unavailable })] : []),
  ].join(' · ');

  if (started !== null) {
    return (
      <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
        <div className={classes.stack} role="status">
          <p className={classes.scope}>{t('releaseMatch.started')}</p>
          {onViewJob === undefined ? null : (
            <Button variant="default" size="sm" onClick={() => onViewJob(started)}>
              {t('releaseMatch.viewJob')}
            </Button>
          )}
        </div>
      </div>
    );
  }

  const filesReady = lookup.done && records.length > 0;
  const releaseChanged = editorErrorCode(prepare.error ?? start.error) === 'refinement_release_changed';
  const configurationAlert = configurationError === null ? null : (
    <Alert color="yellow" variant="light" p="xs" role="alert">
      {t('newJob.configurationLoadFailed')}
    </Alert>
  );

  if (review !== null) {
    const confirmationId = review.preview.confirmation_id ?? null;
    return (
      <div className={layout.panel}>
        <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
          <div className={classes.stack}>
            <p className={classes.scope}>{scopeLine}</p>
            {configurationAlert}
            <ReviewSummary
              preview={review.preview}
              scopeNote={review.scope === 'matched' ? t('releaseMatch.scopeMatched', { count: review.fileCount }) : t('releaseMatch.scopeAll', { count: review.fileCount })}
            />
            {start.isError ? <ErrorNote error={start.error} onRetry={releaseChanged ? reloadRelease : undefined} retryLabel={t('releaseMatch.reloadRelease')} /> : null}
          </div>
        </div>
        <EditorFooter host={footerHost}>
          <div className={classes.reviewOptions}>
            <span className={classes.caption}>{t('releaseMatch.overwriteHint')}</span>
            <Switch
              size="sm"
              label={t('newJob.rememberConfiguration')}
              checked={remember}
              disabled={start.isPending}
              onChange={(event) => setRemember(event.currentTarget.checked)}
            />
          </div>
          <div className={`${layout.footerActions} ${classes.reviewActions}`}>
            <Button
              variant="default"
              size="sm"
              disabled={start.isPending}
              onClick={() => {
                start.reset();
                setReview(null);
              }}
            >
              {t('releaseMatch.back')}
            </Button>
            <Button
              size="sm"
              disabled={confirmationId === null}
              loading={start.isPending}
              onClick={() => confirmationId !== null && start.mutate({ confirmationId, rememberConfiguration: remember })}
            >
              {t('releaseMatch.start')}
            </Button>
          </div>
        </EditorFooter>
      </div>
    );
  }

  const canLeaveFind = release !== undefined && filesReady;
  // With no matched file a release can still fill its release-level fields into every selected file.
  const canLeaveMatch = duplicates.size === 0 && (matchedCount > 0 || provided.common.length > 0);
  const canApplyToAll = unmatchedCount > 0 && provided.common.length > 0;
  const applyAllDisabled = !hasCommonField || prepare.isPending;
  const applyMatchedDisabled = fields.length === 0 || prepare.isPending;

  return (
    <div className={layout.panel}>
      <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
        <div className={classes.stack}>
          <p className={classes.scope}>{scopeLine}</p>
          {configurationAlert}
          {lookup.error !== null ? (
            <Alert color="yellow" variant="light" p="xs" role="alert">
              {t('releaseMatch.filesFailed')}{' '}
              <Button size="compact-xs" variant="default" onClick={lookup.retry}>
                {t('editorCommon.retry')}
              </Button>
            </Alert>
          ) : lookup.done ? null : (
            <div className={`${classes.progress} live-value`} role="status">
              <Loader size={12} />
              {t('releaseMatch.loadingFiles', { loaded: format.number(lookup.loaded), total: format.number(lookup.total) })}
            </div>
          )}
          <Stepper
            active={step}
            size="xs"
            allowNextStepsSelect={false}
            onStepClick={prepare.isPending ? undefined : setStep}
            aria-label={t('releaseMatch.steps')}
          >
            <Stepper.Step label={t('releaseMatch.stepFind')} />
            <Stepper.Step label={t('releaseMatch.stepMatch')} />
            <Stepper.Step label={t('releaseMatch.stepFields')} />
          </Stepper>
          <div hidden={step !== STEP_FIND}>
            <FindRelease
              local={album}
              firstTitle={locals[0]?.title ?? ''}
              chosen={chosen}
              onSearch={() => setChosen(null)}
              release={{ loading: releaseQuery.isPending && chosen !== null, error: releaseQuery.error, data: release, retry: () => void releaseQuery.refetch() }}
              preferCache={preferCache}
              onPreferCacheChange={(checked) => {
                setCacheOverride(checked);
                if (chosen !== null) reloadRelease();
              }}
              onChoose={(next) => {
                setChosen(next);
                reloadRelease();
              }}
            />
          </div>
          {step === STEP_MATCH && release !== undefined ? (
            <MatchTracks release={release} locals={locals} tracks={tracks} matches={matches} onMatches={setMatches} />
          ) : null}
          {step === STEP_FIELDS && release !== undefined ? (
            <>
              {pendingSuggestions === 0 ? null : (
                <Alert color="yellow" variant="light" p="xs">
                  {t('releaseMatch.pendingSuggestions', { count: pendingSuggestions })}
                </Alert>
              )}
              <ChooseFields release={release} matches={matches} records={records} provided={provided} checked={checked} onToggle={toggleField} />
              {prepare.isError ? <ErrorNote error={prepare.error} onRetry={releaseChanged ? reloadRelease : undefined} retryLabel={t('releaseMatch.reloadRelease')} /> : null}
            </>
          ) : null}
        </div>
      </div>
      <EditorFooter host={footerHost}>
        {step === STEP_FIELDS ? (
          <span className={classes.caption}>
            {hasCommonField && unmatchedCount > 0 ? t('releaseMatch.unmatchedCaption', { count: unmatchedCount }) : t('releaseMatch.overwriteHint')}
          </span>
        ) : (
          <span className={classes.caption} />
        )}
        <div className={layout.footerActions}>
          {step === STEP_FIND ? null : (
            <Button variant="default" size="sm" disabled={prepare.isPending} onClick={() => setStep(step - 1)}>
              {t('releaseMatch.back')}
            </Button>
          )}
          {step === STEP_FIND ? (
            <Button size="sm" disabled={!canLeaveFind} onClick={() => setStep(STEP_MATCH)}>
              {t('releaseMatch.next')}
            </Button>
          ) : step === STEP_MATCH ? (
            <Button size="sm" disabled={!canLeaveMatch} onClick={() => setStep(STEP_FIELDS)}>
              {t('releaseMatch.next')}
            </Button>
          ) : (
            <>
              {canApplyToAll ? (
                <Button
                  variant={matchedCount === 0 ? 'filled' : 'default'}
                  size="sm"
                  disabled={applyAllDisabled}
                  loading={prepare.isPending && prepare.variables === 'all'}
                  onClick={() => prepare.mutate('all')}
                >
                  {t('releaseMatch.applyAll', { count: records.length })}
                </Button>
              ) : null}
              {matchedCount === 0 ? null : (
                <Button size="sm" disabled={applyMatchedDisabled} loading={prepare.isPending && prepare.variables === 'matched'} onClick={() => prepare.mutate('matched')}>
                  {t('releaseMatch.applyMatched', { count: matchedCount })}
                </Button>
              )}
            </>
          )}
        </div>
      </EditorFooter>
    </div>
  );
}
