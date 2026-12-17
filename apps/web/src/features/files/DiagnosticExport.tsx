import { Button, Group, Text } from '@mantine/core';
import { IconDownload } from '@tabler/icons-react';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { MAX_PAGE, type Api } from '../../api/client';
import { queryFields, type ListQuery } from '../../api/query';
import { useFormatters } from '../../i18n/format';
import { JOB_OUTCOMES } from '../jobs/outcomes';

const ALL_JOB_RESULTS: ListQuery = { q: '', conditions: [], outcomes: JOB_OUTCOMES };

class DiagnosticsChanged extends Error {}

/** Fetch and verify the entire export before handing a file to the browser. */
export async function collectDiagnosticExport(
  api: Pick<Api, 'listJobDiagnostics'>,
  jobId: string,
  filter: ListQuery,
  selectedIds: readonly string[] | undefined,
  signal: AbortSignal,
  onProgress: (count: number) => void,
): Promise<Blob> {
  // The list's "Selected only" view shows the selected rows across all filters.
  const query = selectedIds === undefined ? filter : ALL_JOB_RESULTS;
  const selected = selectedIds === undefined ? undefined : new Set(selectedIds);
  const remaining = selected === undefined ? undefined : new Set(selected);
  const seen = new Set<string>();
  const parts: BlobPart[] = [];
  let snapshot: string | undefined;
  let count = 0;

  for (let offset = 0; ; offset += MAX_PAGE) {
    const page = await api.listJobDiagnostics(jobId, query, offset, MAX_PAGE, signal);
    signal.throwIfAborted();
    if (!page.snapshot || page.rows.length > MAX_PAGE) throw new Error('Invalid diagnostics page');
    snapshot ??= page.snapshot;
    if (page.snapshot !== snapshot) throw new DiagnosticsChanged();
    const rows = page.rows.filter(({ file }) => {
      if (!file.id || seen.has(file.id)) throw new DiagnosticsChanged();
      seen.add(file.id);
      if (selected === undefined) return true;
      if (file.file_id == null || !selected.has(file.file_id)) return false;
      remaining?.delete(file.file_id);
      return true;
    });
    if (rows.length > 0) {
      // Encode one page at a time so a large export requires neither a full object graph nor one large JSON string.
      parts.push(new Blob([count > 0 ? ',\n' : '\n', rows.map((row) => JSON.stringify(row)).join(',\n')]));
      count += rows.length;
      onProgress(count);
    }
    if (page.rows.length < MAX_PAGE) break;
  }

  if (remaining?.size) throw new DiagnosticsChanged();
  const metadata = { job_id: jobId, snapshot, query: queryFields(query), selected_ids: selectedIds, count };
  return new Blob([JSON.stringify(metadata).slice(0, -1), ',"rows":[', ...parts, '\n]}\n'], { type: 'application/json' });
}

export function DiagnosticExport({ jobId, query, selectedIds, disabled }: {
  jobId: string;
  query: ListQuery;
  selectedIds?: readonly string[];
  disabled: boolean;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const format = useFormatters();
  const controller = useRef<AbortController | null>(null);
  const [progress, setProgress] = useState<number | null>(null);
  const [error, setError] = useState<'changed' | 'failed' | null>(null);
  useEffect(() => () => controller.current?.abort(), []);

  async function exportDiagnostics() {
    if (disabled || controller.current !== null) return;
    const own = new AbortController();
    controller.current = own;
    setError(null);
    setProgress(0);
    try {
      const blob = await collectDiagnosticExport(api, jobId, query, selectedIds, own.signal, setProgress);
      if (own.signal.aborted) return;
      const url = URL.createObjectURL(blob);
      const link = document.createElement('a');
      link.href = url;
      link.download = `job-${encodeURIComponent(jobId)}-diagnostics.json`;
      document.body.append(link);
      try {
        link.click();
      } finally {
        link.remove();
        window.setTimeout(() => URL.revokeObjectURL(url), 1_000);
      }
    } catch (cause) {
      if (!own.signal.aborted) setError(cause instanceof DiagnosticsChanged ? 'changed' : 'failed');
    } finally {
      if (controller.current === own) {
        controller.current = null;
        if (!own.signal.aborted) setProgress(null);
      }
    }
  }

  function cancel() {
    controller.current?.abort();
    controller.current = null;
    setProgress(null);
  }

  return (
    <Group gap="xs">
      <Button
        size="compact-sm"
        variant="default"
        mih={32}
        leftSection={<IconDownload size={14} aria-hidden />}
        disabled={disabled || progress !== null}
        onClick={() => void exportDiagnostics()}
      >
        {t('diagnostics.export', { defaultValue: 'Export diagnostics' })}
      </Button>
      {progress === null ? null : (
        <>
          <Text size="sm" role="status">
            {t('diagnostics.exporting', { defaultValue: 'Preparing diagnostics… {{formatted}} results', formatted: format.number(progress) })}
          </Text>
          <Button size="compact-sm" variant="subtle" onClick={cancel}>{t('selection.cancel')}</Button>
        </>
      )}
      {error === null ? null : (
        <Text size="sm" role="alert" c="red">
          {error === 'changed'
            ? t('diagnostics.exportChanged', { defaultValue: 'The results changed during export. Try again.' })
            : t('diagnostics.exportFailed', { defaultValue: 'Could not export diagnostics. Try again.' })}
        </Text>
      )}
    </Group>
  );
}
