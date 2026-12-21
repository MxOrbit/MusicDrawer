import { Alert, Badge, Button, Group, Loader, Stack, Table, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { libraryHref } from '../shell/FolderTree';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, isJobInterrupted, type FileErrorDetail, type FileResult, type Job, type JobFileDetails, type SourceDiagnostic, type SourceOutcome } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { parentPath } from '../library/paths';
import { RunZone } from '../files/FileRow';
import { ArchiveSelectionDetails } from '../musicArchive/ArchiveSelectionDetails';
import { useShell } from '../shell/ShellContext';
import { catalogName } from '../tagging/catalogs';
import { useProviderName } from './JobRunStatus';
import { JobAttempts } from './JobAttempts';
import { ArchiveReview } from './ArchiveReview';
import { useJob, useJobFileDetails } from './queries';
import { reasonLabel, resultReasons, selectedTagFieldLabel } from './labels';
import { UsageMetrics } from './UsageMetrics';
import classes from './FileDiagnostics.module.css';

const SOURCE_COLORS: Record<SourceOutcome, string> = {
  found: 'green',
  no_data: 'gray',
  no_match: 'gray',
  failed: 'red',
  not_queried: 'gray',
};

/** A reason that only says again what the outcome word says. */
const REASON_OF_OUTCOME: Partial<Record<SourceOutcome, string[]>> = {
  no_data: ['tag_no_data'],
  no_match: ['no_match'],
};

const ARCHIVE_ATTACHMENT_LABELS: Partial<Record<string, string>> = {
  linked: 'musicArchive.attachmentLinked',
  skipped: 'musicArchive.attachmentSkipped',
};

/**
 * Load recorded errors, source activity and field attribution when the file panel opens.
 */
export function FileDiagnostics({ jobId, rowKey, result, jobKind }: { jobId: string; rowKey: string; result: FileResult; jobKind: Job['kind'] | null }) {
  const { t } = useTranslation();
  const details = useJobFileDetails(jobId, rowKey);

  if (details.isPending) {
    return <Group justify="center" p="xs" role="status" aria-label={t('diagnostics.loading')}><Loader size="xs" /></Group>;
  }
  if (details.isError) {
    return (
      <Stack gap="xs">
        {jobKind === 'archive_music' ? <ArchiveOutputPaths copies={result.copies ?? []} links={result.links} /> : null}
        <Alert color="red" role="alert" p="xs">
          <Group justify="space-between">
            <Text size="sm">{t('diagnostics.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void details.refetch()}>{t('files.retry')}</Button>
          </Group>
        </Alert>
      </Stack>
    );
  }
  // Nothing recorded is only worth saying where someone looks for a cause, which is a failure.
  const failed = result.status === 'failed';
  return (
    <>
      <DiagnosticsBody details={details.data} result={result} jobKind={jobKind} absenceNote={failed ? 'diagnostics.noCause' : null} />
      {jobKind === 'archive_music' && failed && result.reason === 'album_attachment_failed' && (
        <ArchiveReview key={jobId + '/' + rowKey} jobId={jobId} rowId={rowKey} />
      )}
    </>
  );
}

function ArchiveFolder({ quoted }: { quoted: string }) {
  const { t } = useTranslation();
  const label = <bdi className={classes.message} translate="no">{quoted}</bdi>;
  // Rust debug strings can contain escapes that JSON cannot decode.
  let path: unknown;
  try {
    path = JSON.parse(quoted);
  } catch {
    return label;
  }
  if (typeof path !== 'string' || path.split('/').some(part => !part || part === '.' || part === '..')) return label;
  return <Link to={libraryHref(path)} aria-label={t('directoryPicker.openFolder', { name: path })}>{label}</Link>;
}

// Historical archive results store the paths and cause in a single message.
function ArchiveDiagnostic({ message, attachment = false }: { message: string; attachment?: boolean }) {
  const { t } = useTranslation();
  const match = attachment
    ? /^Verify original group inputs at "(?:[^"\\]|\\.)*" before moving attachments to ("(?:[^"\\]|\\.)*") · (.*)$/s.exec(message)
    : /^Cannot reuse ("(?:[^"\\]|\\.)*") before its previous album's attachments have been secured: (.*)$/s.exec(message);
  const original = <pre className={classes.message} dir="auto" translate="no">{message}</pre>;
  const cause = match?.[2] ?? message;
  const ancestry = cause === 'Directory ancestry no longer matches the archive checkpoint';
  if (!match && !(attachment && ancestry)) return original;
  const output = /^(?:Missing planned group output|Group output changed at) (.+)$/s.exec(cause);
  const conflict = /^Conflicting music at (.+)$/s.exec(cause);
  return (
    <>
      {!attachment && <Text size="sm" fw={600}>{t('diagnostics.archiveBlocked')}</Text>}
      {match?.[1] && <div>
        {attachment && <Text size="sm">{t('fileOrganization.attachmentTarget')}</Text>}
        <ArchiveFolder quoted={match[1]} />
      </div>}
      {ancestry && (
        <Text size="sm">{t('diagnostics.folderUnverified')}</Text>
      )}
      {conflict?.[1] && (
        <Text size="sm" className={classes.message}>
          {t('diagnostics.albumUnverified')} <ArchiveFolder quoted={conflict[1]} />
        </Text>
      )}
      {output ? (
        <Text size="sm" className={classes.message}>
          {t('diagnostics.trackUnverified')} <bdi translate="no">{output[1]}</bdi>
        </Text>
      ) : <Text size="sm">{t('diagnostics.albumFilesPending')}</Text>}
      <details>
        <summary>{t('cleanup.recoveryGuide.technical')}</summary>
        {original}
      </details>
    </>
  );
}

export function FileErrorList({ errors }: { errors: FileErrorDetail[] }) {
  const { t } = useTranslation();
  return (
    <ul className={classes.list}>
      {errors.map((error, index) => (
        <li key={`${error.stage}-${index}`} className={classes.item}>
          <span className={classes.name}>{t(`diagnostics.stage.${error.stage}`, { defaultValue: error.stage })}</span>
          {error.stage === 'plan' ? <ArchiveDiagnostic message={error.message} /> : (
            <pre className={classes.message} dir="auto" translate="no">{error.message}</pre>
          )}
        </li>
      ))}
    </ul>
  );
}

/**
 * The recorded cause for a whole job, in one alert for the job page and for the inspector on other pages.
 * A failed job says so. A job still active says only that its latest attempt hit an error and that it retries.
 */
export function JobFailureAlert({ job }: { job: Job }) {
  const { t } = useTranslation();
  const failure = job.failure;
  if (isJobInterrupted(job)) return null;
  if (job.result === 'failed' || (job.result === 'partially_failed' && (job.reason || failure != null))) {
    if (job.kind === 'library_delete' && !job.reason && failure == null) return null;
    return (
      <Alert color="red" title={t('detail.failureReason')} role="alert">
        {job.reason ? <Text size="sm">{reasonLabel(t, job.reason)}</Text> : null}
        {failure == null ? null : <FileErrorList errors={[failure]} />}
        {job.reason || failure != null ? null : <Text size="sm">{t('detail.noCause')}</Text>}
      </Alert>
    );
  }
  if (isJobActive(job) && failure != null) {
    return (
      <Alert color="yellow" title={t('detail.retrying')} role="status">
        <Text size="sm">{t('detail.retryingNote')}</Text>
        <FileErrorList errors={[failure]} />
      </Alert>
    );
  }
  return null;
}

function DiagnosticsBody({ details, result, jobKind, absenceNote }: {
  details: JobFileDetails;
  result: FileResult;
  jobKind: Job['kind'] | null;
  absenceNote: string | null;
}) {
  const { t } = useTranslation();
  const { request } = useShell();
  const row = request?.mode === 'file' || request?.mode === 'record' ? request : null;
  const archivesMusic = jobKind === 'archive_music';
  const showUsage = jobKind !== 'refine';
  const albumPlans = distinctAlbumPlans(details);
  const reasons = resultReasons(result);
  const attachments = details.attachments ?? [];
  const copies = [...new Set([...(result.copies ?? []), ...(details.copies ?? [])])];
  const links = [...new Set(result.links)];
  const showOutputs = jobKind === 'archive_music' && (copies.length > 0 || links.length > 0);
  const partial = details.partial_album || reasons.includes('album_partial');
  const kept = details.collision_kept || reasons.includes('album_collision_kept');
  const selection = archivesMusic ? details.archive_selection : null;
  const deletions = archivesMusic ? (details.archive_deletion_previews ?? []) : [];
  const conflictingPaths = [...new Set(details.archive_conflicting_paths)];
  const blockers = blockingResults(details);
  const issue = result.outcome === 'failed' || result.outcome === 'blocked' || result.outcome === 'needs_review';
  if (!showOutputs && selection == null && deletions.length === 0 && albumPlans.length === 0 && attachments.length === 0
    && !partial && !kept && conflictingPaths.length === 0 && blockers.length === 0 && !issue
    && details.file_errors.length === 0 && details.sources.length === 0) {
    return absenceNote === null ? null : <Text size="sm" c="dimmed">{t(absenceNote)}</Text>;
  }
  const primary = details.album_plan;
  const target = result.actual_path !== '' && result.actual_path !== result.path
    ? primary && (primary.target === '' || result.actual_path.startsWith(`${primary.target}/`))
      ? primary.target : parentPath(result.actual_path)
    : null;
  const extraFolders = new Set([...links, ...copies].map(parentPath));
  return (
    <Stack gap="sm" component="section" aria-label={t('diagnostics.title')}>
      {selection == null ? null : <ArchiveSelectionDetails selection={selection} />}
      {deletions.length > 0 ? <ArchiveDeletionDetails previews={deletions} /> : null}
      {showOutputs ? <ArchiveOutputPaths links={links} copies={copies} /> : null}
      {albumPlans.map((plan) => {
        const primary = plan === details.album_plan;
        const mainMove = primary && (plan.action === 'join' || plan.action === 'disambiguate' || plan.action === 'merge')
          && result.actual_path !== '' && (result.status === 'updated' || result.actual_path !== result.path)
          && (plan.target === '' || result.actual_path.startsWith(`${plan.target}/`));
        const arrived = mainMove || extraFolders.has(plan.target);
        return (
          <AlbumPlanDetails
            key={plan.target}
            plan={plan}
            arrived={arrived}
            showReason={arrived && (!primary || !reasons.includes(ALBUM_ACTION_REASON[plan.action]))}
          />
        );
      })}
      {kept ? <CollisionNote directory={target} /> : null}
      {partial ? (
        <Text size="sm">{t('fileOrganization.partialHint')}</Text>
      ) : null}
      {attachments.length > 0 ? <AttachmentDetails attachments={attachments} /> : null}
      {details.file_errors.length > 0 ? (
        <Stack gap={4}>
          <Text component="h3" size="sm" fw={600} m={0}>{t('diagnostics.fileErrors')}</Text>
          <FileErrorList errors={details.file_errors} />
        </Stack>
      ) : absenceNote !== null && !attachments.some(item => item.message) ? <Text size="sm" c="dimmed">{t(absenceNote)}</Text> : null}
      {conflictingPaths.length > 0 ? (
        <Stack gap={4}>
          <Text component="h3" size="sm" fw={600} m={0}>{t('diagnostics.conflictingPaths', { defaultValue: 'Conflicting paths' })}</Text>
          <EvidencePaths paths={conflictingPaths} />
        </Stack>
      ) : null}
      {blockers.length > 0 ? <ArchiveBlockers causes={blockers} jobId={row?.jobId} visited={row ? [row.rowKey] : []} /> : null}
      {details.sources.length > 0 ? (
        <Stack gap={4}>
          <Text component="h3" size="sm" fw={600} m={0}>{t(archivesMusic ? 'diagnostics.albumSources' : 'diagnostics.sources')}</Text>
          {archivesMusic ? (
            <Text size="xs" c="dimmed">{t(selection?.contributions && Object.keys(selection.contributions).length > 0
              ? 'musicArchive.comparison.albumLookup' : 'diagnostics.albumLookupHint')}</Text>
          ) : null}
          {showUsage && details.sources.some(({ usage }) => usage != null) ? (
            <Text size="xs" c="dimmed">{t('diagnostics.lookupUsageHint')}</Text>
          ) : null}
          <ul className={classes.list}>
            {details.sources.map((source) => (
              <SourceRow
                key={source.catalog}
                source={source}
                updatedFields={archivesMusic ? [] : result.updated_fields}
                showUsage={showUsage}
              />
            ))}
          </ul>
        </Stack>
      ) : null}
      {issue && row?.jobId !== undefined ? (
        <EvidenceDisclosure label={t('diagnostics.runAttempts', { defaultValue: 'Run attempts' })}>
          <RunAttempts jobId={row.jobId} />
        </EvidenceDisclosure>
      ) : null}
    </Stack>
  );
}

type RootCause = NonNullable<JobFileDetails['archive_root_causes']>[number];

function blockingResults(details: JobFileDetails): RootCause[] {
  const byPath = new Map<string, RootCause>((details.archive_blocked_by ?? []).map((path) => [path, { path }]));
  for (const cause of details.archive_root_causes ?? []) byPath.set(cause.path, cause);
  return [...byPath.values()];
}

function EvidencePaths({ paths }: { paths: readonly string[] }) {
  return (
    <ul className={classes.list}>
      {paths.map((path) => <li key={path}><bdi className={classes.message} translate="no">{path}</bdi></li>)}
    </ul>
  );
}

function ArchiveBlockers({ causes, jobId, visited }: { causes: readonly RootCause[]; jobId?: string; visited: readonly string[] }) {
  const { t } = useTranslation();
  return (
    <Stack gap={4}>
      <Text component="h3" size="sm" fw={600} m={0}>{t('diagnostics.blockedBy', { defaultValue: 'Blocking results' })}</Text>
      <ul className={classes.list}>
        {causes.map(({ path, row_id, file_id }) => (
          <li key={path}>
            {jobId && row_id && !visited.includes(row_id) ? (
              <EvidenceDisclosure label={<bdi translate="no">{path}</bdi>}>
                <ArchiveRootResult jobId={jobId} rowId={row_id} fileId={file_id} visited={[...visited, row_id]} />
              </EvidenceDisclosure>
            ) : <bdi className={classes.message} translate="no">{path}</bdi>}
          </li>
        ))}
      </ul>
    </Stack>
  );
}

function ArchiveRootResult({ jobId, rowId, fileId, visited }: {
  jobId: string;
  rowId: string;
  fileId?: string | null;
  visited: readonly string[];
}) {
  const { t } = useTranslation();
  const api = useApi();
  const details = useJobFileDetails(jobId, rowId);
  const { data: result } = useQuery({
    queryKey: ['jobs', 'items', jobId, 'root-result', rowId, fileId],
    queryFn: async ({ signal }) => (await api.lookupJobFiles(jobId, fileId == null ? [] : [fileId], signal))
      .find((row) => row.id === rowId)?.result ?? null,
    enabled: fileId != null,
    retry: false,
  });
  const blockers = details.data === undefined ? [] : blockingResults(details.data);

  return (
    <Stack gap={4} pt={4}>
      {result == null ? null : <RunZone result={result} kind="archive_music" block />}
      {details.isPending ? (
        <Group role="status" aria-label={t('diagnostics.loading')}><Loader size="xs" /></Group>
      ) : details.isError ? (
        <Alert color="red" role="alert" p="xs">
          <Text size="sm">{t('diagnostics.loadFailed')}</Text>
          <Button size="compact-sm" variant="default" onClick={() => void details.refetch()}>{t('files.retry')}</Button>
        </Alert>
      ) : (
        <>
          {details.data.file_errors.length > 0 ? <FileErrorList errors={details.data.file_errors} /> : null}
          {details.data.archive_conflicting_paths?.length ? <EvidencePaths paths={details.data.archive_conflicting_paths} /> : null}
          {details.data.attachments?.length ? <AttachmentDetails attachments={details.data.attachments} /> : null}
          {blockers.length > 0 ? <ArchiveBlockers causes={blockers} jobId={jobId} visited={visited} /> : null}
        </>
      )}
    </Stack>
  );
}

function EvidenceDisclosure({ label, children }: { label: ReactNode; children: ReactNode }) {
  const [open, setOpen] = useState(false);
  return (
    <details className={classes.disclosure} onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>{label}</summary>
      {open ? children : null}
    </details>
  );
}

function RunAttempts({ jobId }: { jobId: string }) {
  const { t } = useTranslation();
  const job = useJob(jobId);
  if (job.data !== undefined) return <JobAttempts job={job.data} heading={false} />;
  if (job.isError) return <Text size="sm" role="alert">{t('workflow.attemptsFailed')}</Text>;
  return <Group role="status" aria-label={t('detail.loading')}><Loader size="xs" /></Group>;
}

function ArchiveDeletionDetails({ previews }: { previews: NonNullable<JobFileDetails['archive_deletion_previews']> }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const title = t('musicArchive.deletionPreview.title');
  const categories = ['exclusive_lyrics', 'managed_links'] as const;
  return (
    <Stack gap="xs" component="section" aria-label={title}>
      <Text component="h3" size="sm" fw={600} m={0}>{title}</Text>
      {previews.map(({ path, prepared, removed }) => (
        <Table key={path} captionSide="top" fz="xs" horizontalSpacing={4} className={classes.deletionCounts}>
          <Table.Caption><bdi translate="no">{`/${path}`}</bdi></Table.Caption>
          <Table.Thead>
            <Table.Tr>
              <Table.Td />
              <Table.Th scope="col">{t('musicArchive.deletionPreview.prepared')}</Table.Th>
              <Table.Th scope="col">{t('musicArchive.deletionPreview.removed')}</Table.Th>
            </Table.Tr>
          </Table.Thead>
          <Table.Tbody>
            {categories.map((category) => (
              <Table.Tr key={category}>
                <Table.Th scope="row">{t(`musicArchive.deletionPreview.${category}`)}</Table.Th>
                <Table.Td>{format.number(prepared[category])}</Table.Td>
                <Table.Td>{format.number(removed[category])}</Table.Td>
              </Table.Tr>
            ))}
          </Table.Tbody>
        </Table>
      ))}
    </Stack>
  );
}

function ArchiveOutputPaths({ links, copies }: { links: string[]; copies: string[] }) {
  const { t } = useTranslation();
  const groups = [
    { label: 'files.linkedAs', paths: links },
    { label: 'diagnostics.copies', paths: copies },
  ].filter(({ paths }) => paths.length > 0);
  if (groups.length === 0) return null;
  return (
    <dl className={classes.albumPaths}>
      {groups.map(({ label, paths }) => (
        <div key={label}>
          <dt>{t(label)}</dt>
          {paths.map((path) => <dd key={path} dir="auto" translate="no">{`/${path}`}</dd>)}
        </div>
      ))}
    </dl>
  );
}

function CollisionNote({ directory }: { directory: string | null }) {
  const { t } = useTranslation();
  const { open } = useShell();
  return (
    <Stack gap={6}>
      <Text size="sm">{t('fileOrganization.collisionHint')}</Text>
      {directory === null ? null : (
        <Button
          classNames={{ root: classes.shortcut, label: classes.shortcutLabel }}
          size="compact-sm"
          variant="light"
          onClick={() => open({ mode: 'action', kind: 'find_duplicates', target: { kind: 'folder', directory } })}
        >
          {t('fileOrganization.findDuplicatesHere')}
        </Button>
      )}
    </Stack>
  );
}

function AttachmentDetails({ attachments }: { attachments: NonNullable<JobFileDetails['attachments']> }) {
  const { t } = useTranslation();
  return (
    <Stack gap={4} component="section" aria-label={t('fileOrganization.attachments')}>
      <Text component="h3" size="sm" fw={600} m={0}>{t('fileOrganization.attachments')}</Text>
      <ul className={classes.list}>
        {attachments.map(({ source, target, action, message }, index) => (
          <li key={`${source}:${target}:${action}:${index}`} className={classes.item}>
            <span className={classes.name}>{t(ARCHIVE_ATTACHMENT_LABELS[action] ?? `fileOrganization.attachmentAction.${action}`, { defaultValue: action })}</span>
            <dl className={classes.albumPaths}>
              {source === '' ? null : (
                <div>
                  <dt>{t('fileOrganization.attachmentSource')}</dt>
                  <dd dir="auto" translate="no">
                    {action === 'retained' && (message?.startsWith('Verify original group inputs at ')
                      || message === 'Directory ancestry no longer matches the archive checkpoint')
                      ? <Link to={libraryHref(source)}>{source}</Link> : source}
                  </dd>
                </div>
              )}
              {target === '' || target === source ? null : (
                <div>
                  <dt>{t('fileOrganization.attachmentTarget')}</dt>
                  <dd dir="auto" translate="no">{target}</dd>
                </div>
              )}
            </dl>
            {message && action === 'retained' ? <ArchiveDiagnostic message={message} attachment /> : (
              message && <pre className={classes.message} dir="auto" translate="no">{message}</pre>
            )}
          </li>
        ))}
      </ul>
    </Stack>
  );
}

type AlbumPlan = NonNullable<JobFileDetails['album_plan']>;

function distinctAlbumPlans(details: JobFileDetails): AlbumPlan[] {
  const plans = new Map<string, AlbumPlan>();
  if (details.album_plan) plans.set(details.album_plan.target, details.album_plan);
  for (const plan of details.other_album_plans ?? []) {
    if (!plans.has(plan.target)) plans.set(plan.target, plan);
  }
  return [...plans.values()];
}

const ALBUM_ACTION_REASON: Record<AlbumPlan['action'], string> = {
  disambiguate: 'album_disambiguated',
  join: 'album_joined',
  merge: 'album_merged',
  cycle: 'album_dependency_cycle',
};

function AlbumPlanDetails({ plan, arrived, showReason }: { plan: AlbumPlan; arrived: boolean; showReason: boolean }) {
  const { t } = useTranslation();
  const folders = [
    ['albumPlanning.source', plan.source],
    ['albumPlanning.proposed', plan.proposed],
    [arrived ? 'albumPlanning.actual' : 'albumPlanning.target', plan.target],
  ] as const;

  return (
    <Stack gap="xs" className={classes.item}>
      <Text component="h3" size="sm" fw={600} m={0}>{t('albumPlanning.decision')}</Text>
      {showReason ? <Text size="sm">{reasonLabel(t, ALBUM_ACTION_REASON[plan.action])}</Text> : null}
      <Text size="sm">{t(`albumPlanning.causes.${plan.cause}`)}</Text>
      <dl className={classes.albumPaths}>
        {folders.map(([label, path]) => (
          <div key={label}>
            <dt>{t(label)}</dt>
            <dd dir="auto">{path === '' ? t('directoryPicker.root') : `/${path}`}</dd>
          </div>
        ))}
      </dl>
      {plan.retained?.length ? (
        <div>
          <Text size="xs" c="dimmed">{t('albumPlanning.retained')}</Text>
          <ul className={classes.retained}>
            {plan.retained.map((path) => <li key={path} dir="auto">{path}</li>)}
          </ul>
        </div>
      ) : null}
    </Stack>
  );
}

function SourceRow({ source, updatedFields, showUsage }: {
  source: SourceDiagnostic;
  updatedFields: FileResult['updated_fields'];
  showUsage: boolean;
}) {
  const { t, i18n } = useTranslation();
  const providerName = useProviderName();
  const reason = source.reason ?? null;
  const showReason = reason !== null && !REASON_OF_OUTCOME[source.outcome]?.includes(reason);
  const written = source.fields.filter((field) => updatedFields.includes(field));
  const format = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language, { style: 'short', type: 'unit' });
  const fieldNames = (fields: SourceDiagnostic['fields']) => format.format(fields.map((field) => {
    const label = selectedTagFieldLabel(t, field);
    const provider = source.field_providers?.[field];
    return provider == null ? label : t('diagnostics.fieldFromProvider', { field: label, provider: providerName(provider) });
  }));
  return (
    <li className={classes.item}>
      <div className={classes.head}>
        <span className={classes.name}>{catalogName(t, source.catalog)}</span>
        <Badge variant="light" color={SOURCE_COLORS[source.outcome]} size="sm" classNames={{ root: classes.outcomeBadge, label: classes.outcomeLabel }}>
          {t(`diagnostics.outcome.${source.outcome}`)}
        </Badge>
      </div>
      {source.confidence == null ? null : <span className={classes.detail}>{t(`diagnostics.confidence.${source.confidence}`)}</span>}
      {showReason ? <span className={classes.detail}>{reasonLabel(t, reason)}</span> : null}
      {source.fields.length > written.length ? (
        <span className={classes.detail}>{t('diagnostics.contributedFields', { fields: fieldNames(source.fields) })}</span>
      ) : null}
      {written.length > 0 ? <span className={classes.detail}>{t('diagnostics.writtenFields', { fields: fieldNames(written) })}</span> : null}
      {showUsage && source.usage ? <dl className={classes.usage}><UsageMetrics usage={source.usage} showZero={false} /></dl> : null}
      {showUsage && !source.usage && source.outcome !== 'not_queried' ? (
        <span className={classes.detail}>{t('diagnostics.usageUnavailable')}</span>
      ) : null}
      {source.errors.map((error, index) => (
        <div key={`${error.field ?? ''}-${index}`}>
          {error.field == null ? null : <span className={classes.detail}>{selectedTagFieldLabel(t, error.field)}</span>}
          <pre className={classes.message} dir="auto" translate="no">{error.message}</pre>
        </div>
      ))}
    </li>
  );
}
