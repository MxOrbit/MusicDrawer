import { Alert, Badge, Button, Checkbox, Group, Stack, Text, Title, UnstyledButton } from '@mantine/core';
import { IconTrash } from '@tabler/icons-react';
import { useCallback, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { DuplicateFile, DuplicateGroup, DuplicateMatchLevel, DuplicateState, Job } from '../../api/types';
import { hasMetadata } from '../../api/types';
import { useFormatters, type Formatters } from '../../i18n/format';
import { FileErrorList } from '../jobs/FileDiagnostics';
import { errorLabel } from '../jobs/labels';
import { splitFilePath } from '../library/paths';
import { ViewerModal, type ViewerTarget } from '../viewer/ViewerModal';
import { DeleteDuplicatesModal } from './DeleteDuplicatesModal';
import classes from './Duplicates.module.css';
import { activeFiles, defaultDeletion, isUnresolvedTimeout, levelOf, matchesOf, unprotectedCopies, visibleFiles } from './groups';
import { useKeepDuplicates } from './queries';

const STATE_COLORS: Record<DuplicateState, string> = {
  open: 'blue',
  kept: 'gray',
  deleting: 'yellow',
  resolved: 'green',
  conflict: 'red',
};

interface DuplicateGroupCardProps {
  job: Job;
  group: DuplicateGroup;
  filter: DuplicateMatchLevel;
}

export function DuplicateGroupCard({ job, group, filter }: DuplicateGroupCardProps) {
  const { t, i18n } = useTranslation();
  const format = useFormatters();
  const keep = useKeepDuplicates(job.id, group.id);
  const [reviewing, setReviewing] = useState<string[] | null>(null);
  const [viewing, setViewing] = useState<ViewerTarget | null>(null);
  const comparison = useRef<HTMLDivElement>(null);
  const [moreColumns, setMoreColumns] = useState(false);
  const updateScrollHint = useCallback(() => {
    const viewport = comparison.current;
    if (viewport !== null) {
      setMoreColumns(viewport.scrollWidth - viewport.clientWidth - Math.abs(viewport.scrollLeft) > 1);
    }
  }, []);

  useLayoutEffect(() => {
    const viewport = comparison.current;
    if (viewport === null) return;
    const observer = new ResizeObserver(updateScrollHint);
    observer.observe(viewport);
    if (viewport.firstElementChild !== null) observer.observe(viewport.firstElementChild);
    updateScrollHint();
    return () => observer.disconnect();
  }, [updateScrollHint]);

  const visible = visibleFiles(group, filter);
  const deleted = new Set(group.deleted);
  const recommended = visible.find((file) => file.path === group.recommended && !deleted.has(file.path));
  const files = recommended === undefined ? visible : [recommended, ...visible.filter((file) => file !== recommended)];
  const proposal = useMemo(() => defaultDeletion(group, filter), [group, filter]);
  const resetKey = `${filter}|${group.state}|${group.deleted.join('\n')}`;
  const [choice, setChoice] = useState<{ key: string; paths: ReadonlySet<string> } | null>(null);
  const chosen = choice !== null && choice.key === resetKey ? choice.paths : proposal;
  const unprotected = unprotectedCopies(group, filter, chosen);
  const selectable = activeFiles(group, filter).length > 0;
  const canAct = group.state === 'open' && selectable;
  const hiddenCount = group.files.length - files.length;
  const diagnostic = group.diagnostic;
  const numbers = new Map(group.files.map((file, index) => [file.path, index + 1]));
  const copyNumber = (path: string) => numbers.get(path) ?? 0;
  const headingId = `duplicate-group-${group.id}`;
  const headingFile = files.find((file) => file.path === group.recommended) ?? files[0];
  const headingName = headingFile === undefined ? '' : headingFile.media?.title || splitFilePath(headingFile.path).name;
  const reasonKey = group.recommendation_reason == null ? null : `duplicates.recommendationReason.${group.recommendation_reason}`;

  function toggle(path: string) {
    const next = new Set(chosen);
    if (!next.delete(path)) {
      next.add(path);
    }
    setChoice({ key: resetKey, paths: next });
  }

  const keepFailure = keep.error instanceof ApiError ? errorLabel(t, keep.error) : null;

  return (
    <article className={classes.group} aria-labelledby={headingId}>
      <Group justify="space-between" align="flex-start" wrap="wrap" gap="xs">
        <div className={classes.groupTitle}>
          <Group gap="xs" wrap="wrap" align="baseline">
            <Title order={4} size="h5" id={headingId} dir="auto">
              {headingName}
            </Title>
            <Badge size="sm" variant="outline" color="gray">
              {t('duplicates.group.count', { count: files.length })}
            </Badge>
          </Group>
          {reasonKey === null && numbers.has(group.recommended) ? (
            <Text size="sm" c="dimmed">
              {t('duplicates.group.historicalRecommendation', { number: format.number(copyNumber(group.recommended)) })}
            </Text>
          ) : recommended !== undefined && reasonKey !== null && i18n.exists(reasonKey) ? (
            <Text size="sm">
              {t('duplicates.group.recommendation', {
                number: format.number(copyNumber(recommended.path)),
                reason: t(reasonKey),
              })}
            </Text>
          ) : null}
          {headingFile === undefined ? null : (
            <Text size="xs" c="dimmed" className={classes.path} dir="auto">
              {headingFile.path}
            </Text>
          )}
          {group.deleted.length === 0 ? null : (
            <Text size="sm" c="dimmed">
              {t('duplicates.group.deletedCount', { count: group.deleted.length })}
            </Text>
          )}
        </div>
        <Badge variant="light" color={STATE_COLORS[group.state]}>
          {t(`duplicates.state.${group.state}`)}
        </Badge>
      </Group>

      {isUnresolvedTimeout(group) ? <Text size="sm" c="dimmed">{t('reasons.file_busy_timeout')}</Text> : null}

      <div className={classes.comparison} data-more-columns={moreColumns || undefined}>
        <div
          ref={comparison}
          className={classes.scroller}
          role="region"
          tabIndex={0}
          aria-label={t('duplicates.group.compare', { count: files.length })}
          onScroll={updateScrollHint}
        >
          <table className={classes.table}>
            <thead>
              <tr>
                <td />
                {files.map((file) => {
                  const isDeleted = deleted.has(file.path);
                  const number = copyNumber(file.path);
                  return (
                    <th key={file.path} scope="col" className={classes.fileHead} data-deleted={isDeleted || undefined}>
                      <Stack gap={4}>
                        <Group gap={6} wrap="wrap">
                          <Text fw={700} size="sm">
                            {t('duplicates.group.copy', { number })}
                          </Text>
                          {file === recommended && reasonKey !== null ? (
                            <Badge size="xs" variant="outline">
                              {t('duplicates.group.recommended')}
                            </Badge>
                          ) : null}
                          {isDeleted ? (
                            <Badge size="xs" color="red" variant="light">
                              {t('duplicates.group.deleted')}
                            </Badge>
                          ) : null}
                        </Group>
                        {isDeleted || !file.file_id ? (
                          <span className={classes.fileName} dir="auto">{splitFilePath(file.path).name}</span>
                        ) : (
                          <UnstyledButton
                            type="button"
                            className={classes.fileName + ' ' + classes.viewName}
                            dir="auto"
                            title={file.path}
                            aria-label={t('viewer.open', { name: splitFilePath(file.path).name })}
                            onClick={() => file.file_id && setViewing({ fileId: file.file_id, name: splitFilePath(file.path).name })}
                          >
                            {splitFilePath(file.path).name}
                          </UnstyledButton>
                        )}
                        <Checkbox
                          size="xs"
                          label={t('duplicates.group.deleteThis')}
                          aria-label={t('duplicates.group.deleteCopy', { number })}
                          checked={chosen.has(file.path)}
                          disabled={!canAct || isDeleted}
                          onChange={() => toggle(file.path)}
                        />
                      </Stack>
                    </th>
                  );
                })}
              </tr>
            </thead>
            <tbody>
              {comparisonRows(t, format).map((row) => (
                <tr key={row.key}>
                  <th scope="row" className={classes.rowHead}>
                    {row.label}
                  </th>
                  {files.map((file) => (
                    <td key={file.path} data-deleted={deleted.has(file.path) || undefined}>
                      {row.cell(file)}
                    </td>
                  ))}
                </tr>
              ))}
              <tr>
                <th scope="row" className={classes.rowHead}>
                  {t('duplicates.row.matches')}
                </th>
                {files.map((file) => (
                  <td key={file.path} data-deleted={deleted.has(file.path) || undefined}>
                    <ul className={classes.matches}>
                      {matchesOf(group, filter, file.path).map((match) => (
                        <li key={match.other}>
                          {t('duplicates.matchLine', {
                            number: copyNumber(match.other),
                            level: t(`duplicates.level.${levelOf(match.evidence)}`),
                            reason: t(`duplicates.evidence.${match.evidence}`),
                          })}
                        </li>
                      ))}
                    </ul>
                  </td>
                ))}
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      {hiddenCount > 0 ? (
        <Text size="xs" c="dimmed">
          {t('duplicates.group.hidden', { count: hiddenCount })}
        </Text>
      ) : null}

      {group.state === 'conflict' ? (
        <Alert color="red" role="alert">
          {t('duplicates.group.conflict')}
        </Alert>
      ) : null}
      {keep.isError ? (
        <Alert color="red" role="alert">
          {keepFailure === null ? t('duplicates.group.keepFailed') : t('duplicates.group.keepFailedWithDetail', { detail: keepFailure })}
        </Alert>
      ) : null}

      <Group gap="xs" align="center">
        {canAct ? (
          <>
            <Button
              size="compact-md"
              color="red"
              variant="light"
              leftSection={<IconTrash size={16} aria-hidden />}
              disabled={chosen.size === 0 || unprotected.length > 0}
              onClick={() => setReviewing([...chosen])}
            >
              {t('duplicates.group.deleteSelected', { count: chosen.size })}
            </Button>
            <Button size="compact-md" variant="default" loading={keep.isPending} onClick={() => keep.mutate()}>
              {t('duplicates.group.keepAll')}
            </Button>
          </>
        ) : group.state === 'conflict' ? null : (
          <Text size="sm" c="dimmed">
            {t(`duplicates.stateNote.${group.state}`)}
          </Text>
        )}
        {canAct && unprotected.length > 0 ? (
          <Text size="sm" c="red" role="status">
            {t('duplicates.group.needsSurvivor', { copies: unprotected.map(copyNumber).sort((first, second) => first - second).join(', ') })}
          </Text>
        ) : null}
      </Group>

      {diagnostic == null ? null : (
        <Stack gap={4} component="section" aria-label={t('diagnostics.title')}>
          <FileErrorList errors={[diagnostic]} />
        </Stack>
      )}

      <DeleteDuplicatesModal jobId={job.id} groupId={group.id} paths={canAct ? reviewing : null} onClose={() => setReviewing(null)} />
      <ViewerModal target={viewing} onClose={() => setViewing(null)} />
    </article>
  );
}

interface ComparisonRow {
  key: string;
  label: string;
  cell: (file: DuplicateFile) => ReactNode;
}

function comparisonRows(t: ReturnType<typeof useTranslation>['t'], format: Formatters): ComparisonRow[] {
  const unknown = t('duplicates.unknown');
  const orUnknown = <T,>(value: T | null | undefined, show: (present: T) => string) =>
    value === null || value === undefined ? unknown : show(value);

  return [
    {
      key: 'path',
      label: t('duplicates.row.folder'),
      cell: (file) => {
        const { directory } = splitFilePath(file.path);
        return <span className={classes.path} dir="auto">{directory === '' ? t('directoryPicker.root') : `/${directory}`}</span>;
      },
    },
    {
      key: 'duration',
      label: t('duplicates.row.duration'),
      cell: (file) => orUnknown(file.duration_ms, (millis) => format.duration(millis)),
    },
    {
      key: 'codec',
      label: t('duplicates.row.codec'),
      cell: (file) => {
        const quality = file.lossless === null || file.lossless === undefined ? null : file.lossless ? t('duplicates.lossless') : t('duplicates.lossy');
        return orUnknown(file.codec, (codec) => [codec.toUpperCase(), quality].filter((part) => part !== null).join(' · '));
      },
    },
    {
      key: 'bitrate',
      label: t('duplicates.row.bitrate'),
      cell: (file) => orUnknown(file.bitrate_kbps, (kbps) => t('duplicates.kbps', { value: format.number(kbps) })),
    },
    {
      key: 'sampleRate',
      label: t('duplicates.row.sampleRate'),
      cell: (file) => orUnknown(file.sample_rate, (hertz) => t('duplicates.hertz', { value: format.number(hertz) })),
    },
    {
      key: 'bitDepth',
      label: t('duplicates.row.bitDepth'),
      cell: (file) => orUnknown(file.bit_depth, (bits) => t('duplicates.bits', { value: format.number(bits) })),
    },
    {
      key: 'channels',
      label: t('duplicates.row.channels'),
      cell: (file) => orUnknown(file.channels, (channels) => format.number(channels)),
    },
    { key: 'size', label: t('duplicates.row.size'), cell: (file) => format.fileSize(file.size) },
    { key: 'modified', label: t('duplicates.row.modified'), cell: (file) => format.dateTime(file.modified_ms) },
    {
      key: 'metadata',
      label: t('duplicates.row.metadata'),
      cell: (file) => {
        const media = file.media;
        if (!hasMetadata(media)) {
          return t('duplicates.noTags');
        }
        const artistAndTitle = [media.artist, media.title].filter((part): part is string => !!part).join(' — ');
        const albumLine = [
          media.album,
          media.disc === null || media.disc === undefined ? null : t('files.disc', { disc: media.disc }),
          media.track === null || media.track === undefined ? null : t('files.track', { track: media.track }),
          media.has_cover ? t('files.cover') : null,
        ]
          .filter((part): part is string => !!part)
          .join(' · ');
        return (
          <Stack gap={0}>
            {artistAndTitle === '' ? null : <span dir="auto">{artistAndTitle}</span>}
            {albumLine === '' ? null : (
              <span className={classes.muted} dir="auto">
                {albumLine}
              </span>
            )}
          </Stack>
        );
      },
    },
    {
      key: 'lyrics',
      label: t('duplicates.row.lyrics'),
      cell: (file) => {
        const bytes = file.scan_lyrics_bytes ?? file.media?.lyrics_bytes ?? 0;
        const unknown = file.media?.lyrics_unknown === true;
        const unverified = unknown ? t('duplicates.libraryLyrics', { summary: t('files.lyricsUnknown') }) : null;
        if (unverified !== null && bytes === 0) return unverified;
        const summary = bytes > 0 ? t('duplicates.lyricsBytes', { size: bytes }) : t('duplicates.noLyrics');
        const evidence = t(file.scan_lyrics_bytes == null ? 'duplicates.libraryLyrics' : 'duplicates.scanLyrics', { summary });
        return unverified === null ? evidence : <Stack gap={2}><span>{evidence}</span><span>{unverified}</span></Stack>;
      },
    },
  ];
}
