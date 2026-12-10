import { Button, Group, Select, Stack, Text, Title } from '@mantine/core';
import { IconArchive, IconBox, IconClipboardCopy, IconCopy, IconEdit, IconFolderPlus, IconListCheck, IconTag, IconTagOff, IconX } from '@tabler/icons-react';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { currentPath, isJobActive, processedCount, type Job, type JobItem, type JobKind, type ReasonCounts } from '../../api/types';
import { useQueryParam } from '../../app/useQueryParam';
import { useFormatters } from '../../i18n/format';
import { ArchiveAlbumsModal, type ArchiveAlbumsTarget } from '../albumArchive/ArchiveAlbumsModal';
import { GroupAlbumsModal, type GroupAlbumsTarget } from '../albums/GroupAlbumsModal';
import { ArchiveFilesModal, type ArchiveTarget } from '../archive/ArchiveFilesModal';
import { FindDuplicatesModal, type FindDuplicatesTarget } from '../duplicates/FindDuplicatesModal';
import { TagFilesModal, type TagTarget } from '../tagging/TagFilesModal';
import { CopyPathsModal } from './CopyPathsModal';
import classes from './FilesPanel.module.css';
import { ItemList } from './ItemList';
import { filterReasonsFor, reasonLabel } from './labels';
import { useReasonCounts } from './queries';
import { selectedCurrentPaths, selectedKnownPaths, useSelection } from './useSelection';

const ALL_FILES = 'all';

/** Jobs that move files, report missing tags per file and break their outcomes down by reason. */
const REASON_COUNT_KINDS: readonly JobKind[] = ['archive_tracks', 'group_albums', 'archive_albums'];

type BulkAction = 'select' | 'copy';

async function writeClipboard(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

/** Counts the files an outcome filter matches, or null while the count is unknown. */
function matchingCountFor(job: Job, reason: string, reasonCounts: ReasonCounts | undefined): number | null {
  if (reason === '') {
    return processedCount(job);
  }
  if (reason === 'missing_tags') {
    return job.missing_tags;
  }
  return reasonCounts === undefined ? null : (reasonCounts[reason] ?? 0);
}

interface FilesPanelProps {
  job: Job;
  onJobCreated: (job: Job) => void;
  onEditFiles: (paths: string[]) => void;
}

export function FilesPanel({ job, onJobCreated, onEditFiles }: FilesPanelProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const api = useApi();
  const [reasonParam, setReasonParam] = useQueryParam('reason');
  const reason = reasonParam ?? '';
  const { selection, toggle, addMany, replace, clear } = useSelection();
  const [bulk, setBulk] = useState<{ action: BulkAction; loaded: number } | null>(null);
  const [message, setMessage] = useState('');
  const [manualCopyText, setManualCopyText] = useState<string | null>(null);
  const [tagTarget, setTagTarget] = useState<TagTarget | null>(null);
  const [archiveTarget, setArchiveTarget] = useState<ArchiveTarget | null>(null);
  const [groupAlbumsTarget, setGroupAlbumsTarget] = useState<GroupAlbumsTarget | null>(null);
  const [archiveAlbumsTarget, setArchiveAlbumsTarget] = useState<ArchiveAlbumsTarget | null>(null);
  const [duplicatesTarget, setDuplicatesTarget] = useState<FindDuplicatesTarget | null>(null);
  const bulkController = useRef<AbortController | null>(null);

  useEffect(() => () => bulkController.current?.abort(), []);

  const deletedByDuplicates = job.kind === 'find_duplicates' ? job.updated : 0;
  useEffect(() => {
    bulkController.current?.abort();
    clear();
    setMessage('');
    setManualCopyText(null);
    setTagTarget(null);
    setArchiveTarget(null);
    setGroupAlbumsTarget(null);
    setArchiveAlbumsTarget(null);
    setDuplicatesTarget(null);
  }, [deletedByDuplicates, clear]);

  const reasonCounts = useReasonCounts(job, REASON_COUNT_KINDS.includes(job.kind)).data;
  const matchingCount = matchingCountFor(job, reason, reasonCounts);
  const reportsMissingTags = job.kind === 'rename' || REASON_COUNT_KINDS.includes(job.kind);
  const knownReasons = filterReasonsFor(job.kind);
  const reasonOptions = reason === '' || knownReasons.includes(reason) ? knownReasons : [...knownReasons, reason];

  async function loadMatching(action: BulkAction, filterReason: string): Promise<JobItem[] | null> {
    bulkController.current?.abort();
    const controller = new AbortController();
    bulkController.current = controller;
    setBulk({ action, loaded: 0 });
    setMessage('');
    try {
      return await api.fetchAllJobItems(job.id, filterReason === '' ? undefined : filterReason, {
        signal: controller.signal,
        onProgress: (loaded) => setBulk({ action, loaded }),
      });
    } catch {
      if (!controller.signal.aborted) {
        setMessage(t('selection.failed'));
      }
      return null;
    } finally {
      if (bulkController.current === controller) {
        bulkController.current = null;
        setBulk(null);
      }
    }
  }

  async function selectMatching(filterReason: string) {
    const items = await loadMatching('select', filterReason);
    if (items !== null) {
      addMany(items);
      setMessage(t('selection.selected', { count: items.length }));
    }
  }

  async function selectMissingTags() {
    const items = await loadMatching('select', 'missing_tags');
    if (items !== null) {
      replace(items);
      setReasonParam('missing_tags', { replace: true });
      setMessage(t('selection.selected', { count: items.length }));
    }
  }

  async function copyPaths(paths: string[]) {
    if (paths.length === 0) {
      setMessage(t('selection.nothingToCopy'));
      return;
    }
    const text = paths.join('\n');
    if (await writeClipboard(text)) {
      setMessage(t('selection.copied', { count: paths.length }));
    } else {
      setManualCopyText(text);
    }
  }

  async function copyMatching() {
    const items = await loadMatching('copy', reason);
    if (items !== null) {
      await copyPaths(items.map(currentPath));
    }
  }

  function tagSelected() {
    const paths = selectedKnownPaths(selection);
    setTagTarget({ mode: 'paths', paths, unlocatedCount: selection.size - paths.length });
  }

  function archiveSelected() {
    const paths = selectedKnownPaths(selection);
    setArchiveTarget({ paths, unlocatedCount: selection.size - paths.length });
  }

  function groupSelected() {
    const paths = selectedKnownPaths(selection);
    setGroupAlbumsTarget({ paths, unlocatedCount: selection.size - paths.length });
  }

  function archiveAlbumsSelected() {
    const paths = selectedKnownPaths(selection);
    setArchiveAlbumsTarget({ paths, unlocatedCount: selection.size - paths.length });
  }

  function findDuplicatesInSelected() {
    const paths = selectedKnownPaths(selection);
    setDuplicatesTarget({ paths, unlocatedCount: selection.size - paths.length });
  }

  function cancelBulk() {
    bulkController.current?.abort();
  }

  const busy = bulk !== null;
  const resultsStillChanging = isJobActive(job);
  const bulkDisabled = busy || resultsStillChanging;
  const taggableSelectionCount = selectedKnownPaths(selection).length;

  return (
    <section aria-labelledby="files-heading" className={classes.panel}>
      <Title order={3} size="h5" id="files-heading" mb="sm">
        {t('files.heading')}
      </Title>

      <Stack gap="sm" className={classes.controls}>
        <Select
          label={t('files.filter')}
          allowDeselect={false}
          value={reason === '' ? ALL_FILES : reason}
          onChange={(value) => setReasonParam(value === null || value === ALL_FILES ? null : value, { replace: true })}
          data={[
            { value: ALL_FILES, label: t('files.filterAll') },
            ...reasonOptions.map((option) => ({
              value: option,
              label:
                option === 'missing_tags'
                  ? `${reasonLabel(t, option)} (${format.number(job.missing_tags)})`
                  : reasonLabel(t, option),
            })),
          ]}
          comboboxProps={{ withinPortal: true }}
        />

        <Group gap="xs">
          {reportsMissingTags && job.missing_tags > 0 ? (
            <Button
              size="compact-md"
              leftSection={<IconTagOff size={16} aria-hidden />}
              disabled={bulkDisabled}
              onClick={() => void selectMissingTags()}
            >
              {t('selection.selectMissingCount', { count: job.missing_tags })}
            </Button>
          ) : null}
          {reportsMissingTags && job.missing_tags > 0 ? (
            <Button
              size="compact-md"
              variant="light"
              leftSection={<IconTag size={16} aria-hidden />}
              disabled={bulkDisabled}
              onClick={() => setTagTarget({ mode: 'missing_tags', count: job.missing_tags })}
            >
              {t('tagging.tagMissingCount', { count: job.missing_tags })}
            </Button>
          ) : null}
          <Button
            size="compact-md"
            variant="default"
            leftSection={<IconListCheck size={16} aria-hidden />}
            disabled={bulkDisabled}
            onClick={() => void selectMatching(reason)}
          >
            {matchingCount === null
              ? t('selection.selectMatching')
              : t('selection.selectMatchingCount', { count: matchingCount })}
          </Button>
          <Button
            size="compact-md"
            variant="default"
            leftSection={<IconClipboardCopy size={16} aria-hidden />}
            disabled={bulkDisabled}
            onClick={() => void copyMatching()}
          >
            {t('selection.copyMatching')}
          </Button>
        </Group>

        <Group gap="xs" align="center">
          <Text size="sm" fw={500}>
            {selection.size === 0 ? t('selection.none') : t('selection.summary', { count: selection.size })}
          </Text>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconClipboardCopy size={14} aria-hidden />}
            disabled={busy || selection.size === 0}
            onClick={() => void copyPaths(selectedCurrentPaths(selection))}
          >
            {t('selection.copySelected')}
          </Button>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconEdit size={14} aria-hidden />}
            disabled={busy || selection.size === 0}
            onClick={() => onEditFiles(selectedCurrentPaths(selection))}
          >
            {t('refinement.editSelected', { count: selection.size })}
          </Button>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconTag size={14} aria-hidden />}
            disabled={bulkDisabled || taggableSelectionCount === 0}
            onClick={tagSelected}
          >
            {t('tagging.tagSelected', { count: selection.size })}
          </Button>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconArchive size={14} aria-hidden />}
            disabled={bulkDisabled || taggableSelectionCount === 0}
            onClick={archiveSelected}
          >
            {t('archive.action')}
          </Button>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconFolderPlus size={14} aria-hidden />}
            disabled={bulkDisabled || taggableSelectionCount === 0}
            onClick={groupSelected}
          >
            {t('groupAlbums.action')}
          </Button>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconBox size={14} aria-hidden />}
            disabled={bulkDisabled || taggableSelectionCount === 0}
            onClick={archiveAlbumsSelected}
          >
            {t('archiveAlbums.action')}
          </Button>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconCopy size={14} aria-hidden />}
            disabled={bulkDisabled || taggableSelectionCount === 0}
            onClick={findDuplicatesInSelected}
          >
            {t('duplicates.action')}
          </Button>
          <Button
            size="compact-sm"
            variant="subtle"
            leftSection={<IconX size={14} aria-hidden />}
            disabled={busy || selection.size === 0}
            onClick={() => {
              clear();
              setMessage('');
            }}
          >
            {t('selection.clear')}
          </Button>
          {bulk === null ? null : (
            <Group gap="xs">
              <Text size="sm" c="dimmed">
                {t('selection.loading', { loaded: bulk.loaded })}
              </Text>
              <Button size="compact-sm" variant="subtle" onClick={cancelBulk}>
                {t('selection.cancel')}
              </Button>
            </Group>
          )}
        </Group>
        <Text size="sm" role="status" aria-live="polite" c="dimmed" mih="1.25rem">
          {resultsStillChanging && message === '' ? t('selection.waitForJob') : message}
        </Text>
      </Stack>

      <ItemList
        job={job}
        reason={reason}
        selection={selection}
        onToggle={(item) => toggle(item)}
        onRangeSelect={addMany}
        onEdit={(item) => onEditFiles([currentPath(item)])}
      />
      <TagFilesModal
        source={job}
        target={tagTarget}
        onClose={() => setTagTarget(null)}
        onCreated={onJobCreated}
      />
      <ArchiveFilesModal
        source={job}
        target={archiveTarget}
        onClose={() => setArchiveTarget(null)}
        onCreated={onJobCreated}
      />
      <GroupAlbumsModal
        source={job}
        target={groupAlbumsTarget}
        onClose={() => setGroupAlbumsTarget(null)}
        onCreated={onJobCreated}
      />
      <ArchiveAlbumsModal
        source={job}
        target={archiveAlbumsTarget}
        onClose={() => setArchiveAlbumsTarget(null)}
        onCreated={onJobCreated}
      />
      <FindDuplicatesModal
        source={job}
        target={duplicatesTarget}
        onClose={() => setDuplicatesTarget(null)}
        onCreated={onJobCreated}
      />
      <CopyPathsModal text={manualCopyText} onClose={() => setManualCopyText(null)} />
    </section>
  );
}
