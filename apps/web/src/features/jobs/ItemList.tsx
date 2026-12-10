import { Alert, Button, Checkbox, Group, Loader, Text, UnstyledButton } from '@mantine/core';
import { IconArrowBackUp } from '@tabler/icons-react';
import { useWindowVirtualizer } from '@tanstack/react-virtual';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { currentPath, hasMetadata, type Job, type JobItem, type JobKind } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { splitFilePath } from '../library/paths';
import { ViewerModal } from '../viewer/ViewerModal';
import classes from './ItemList.module.css';
import { reasonLabel, tagFieldLabel } from './labels';
import { useJobItems } from './queries';
import { ItemStatusBadge } from './StatusBadge';
import type { Selection } from './useSelection';

const ESTIMATED_ROW_HEIGHT = 88;
const PREFETCH_DISTANCE = 20;

interface ItemListProps {
  job: Job;
  reason: string;
  search?: string;
  selection: Selection;
  onToggle: (item: JobItem) => void;
  onRangeSelect: (items: JobItem[]) => void;
  onFocusSearch?: () => void;
}

export function ItemList({ job, reason, search = '', selection, onToggle, onRangeSelect, onFocusSearch }: ItemListProps) {
  const { t } = useTranslation();
  const query = useJobItems(job.id, reason, search);
  const items = useMemo(() => (query.data?.pages ?? []).flat(), [query.data]);
  const listRef = useRef<HTMLDivElement>(null);
  const lastToggled = useRef<{ jobId: string; reason: string; search: string; path: string } | null>(null);
  const [viewing, setViewing] = useState<string | null>(null);
  const lastViewed = useRef<string | null>(null);

  function openViewer(path: string) {
    lastViewed.current = path;
    setViewing(path);
  }

  function returnToFile() {
    const visible = listRef.current?.querySelectorAll<HTMLButtonElement>('button[data-view-path]');
    const button = visible && Array.from(visible).find(row => row.dataset.viewPath === lastViewed.current);
    if (button) button.focus({ preventScroll: true });
    else onFocusSearch?.();
  }

  const virtualizer = useWindowVirtualizer({
    count: items.length,
    estimateSize: () => ESTIMATED_ROW_HEIGHT,
    overscan: 8,
    scrollMargin: listRef.current?.offsetTop ?? 0,
    getItemKey: (index) => items[index]?.path ?? index,
  });
  const virtualItems = virtualizer.getVirtualItems();
  const lastVisibleIndex = virtualItems[virtualItems.length - 1]?.index ?? -1;
  const { hasNextPage, isFetchingNextPage, fetchNextPage } = query;

  useEffect(() => {
    if (hasNextPage && !isFetchingNextPage && lastVisibleIndex >= items.length - PREFETCH_DISTANCE) {
      void fetchNextPage();
    }
  }, [hasNextPage, isFetchingNextPage, fetchNextPage, lastVisibleIndex, items.length]);

  function handleToggle(index: number, shiftKey: boolean) {
    const item = items[index];
    if (item === undefined) {
      return;
    }
    const previous = lastToggled.current;
    lastToggled.current = { jobId: job.id, reason, search, path: item.path };
    const anchor = shiftKey && previous?.jobId === job.id && previous.reason === reason && previous.search === search
      ? items.findIndex((row) => row.path === previous.path)
      : -1;
    if (anchor !== -1) {
      const [from, to] = anchor < index ? [anchor, index] : [index, anchor];
      onRangeSelect(items.slice(from, to + 1));
    } else {
      onToggle(item);
    }
  }

  function rows() {
    if (query.isPending) {
      return (
        <Group justify="center" p="xl">
          <Loader size="sm" />
        </Group>
      );
    }
    if (query.isError) {
      return (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('files.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void query.refetch()}>
              {t('files.retry')}
            </Button>
          </Group>
        </Alert>
      );
    }
    if (items.length === 0) {
      return (
        <Text c="dimmed" size="sm" py="lg">
          {job.status === 'queued' || job.status === 'running' ? t('detail.waiting') : t('files.empty')}
        </Text>
      );
    }

    return (
      <div>
        <div
          ref={listRef}
          role="list"
          aria-label={t('files.list')}
          className={classes.list}
          style={{ height: virtualizer.getTotalSize() }}
        >
          {virtualItems.map((virtualRow) => {
            const item = items[virtualRow.index];
            if (item === undefined) {
              return null;
            }
            return (
              <div
                key={virtualRow.key}
                ref={virtualizer.measureElement}
                data-index={virtualRow.index}
                role="listitem"
                className={classes.row}
                style={{ transform: `translateY(${virtualRow.start - virtualizer.options.scrollMargin}px)` }}
              >
                <ItemRow
                  item={item}
                  kind={job.kind}
                  selected={selection.has(item.path)}
                  onToggle={(shiftKey) => handleToggle(virtualRow.index, shiftKey)}
                  onView={() => openViewer(currentPath(item))}
                />
              </div>
            );
          })}
        </div>
        {hasNextPage ? (
          <Group justify="center" mt="md">
            <Button variant="default" loading={isFetchingNextPage} onClick={() => void fetchNextPage()}>
              {isFetchingNextPage ? t('files.loadingMore') : t('files.loadMore')}
            </Button>
          </Group>
        ) : null}
      </div>
    );
  }

  return (
    <>
      {rows()}
      <ViewerModal path={viewing} onClose={() => setViewing(null)} restoreFocus={returnToFile} />
    </>
  );
}

interface ItemRowProps {
  item: JobItem;
  kind: JobKind;
  selected: boolean;
  onToggle: (shiftKey: boolean) => void;
  onView: () => void;
}

function ItemRow({ item, kind, selected, onToggle, onView }: ItemRowProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const original = splitFilePath(item.path);
  const current = splitFilePath(currentPath(item));
  const previousName = current.name === original.name ? null : original.name;
  const folderChanged = item.actual_path !== '' && current.directory !== original.directory;
  const folderText = (directory: string) => (directory === '' ? t('directoryPicker.root') : `/${directory}`);
  const links = item.links ?? [];
  const updatedFields = item.updated_fields ?? [];
  const tagResultField = (field: string) =>
    field === 'artwork' ? t('tagging.artwork') : t(`refinement.fields.${field}`);
  const media = item.media ?? null;
  const artistAndTitle = [media?.artist, media?.title].filter((part): part is string => !!part).join(' — ');
  const albumArtist = media?.album_artist === media?.artist ? null : media?.album_artist;
  const albumDetails = [
    media?.album,
    albumArtist ? t('files.albumArtist', { name: albumArtist }) : null,
    media?.date,
    media?.disc === null || media?.disc === undefined ? null : t('files.disc', { disc: media.disc }),
    media?.track === null || media?.track === undefined ? null : t('files.track', { track: media.track }),
  ]
    .filter((part): part is string => !!part)
    .join(' · ');

  return (
    <div className={classes.item} data-selected={selected || undefined}>
      <Checkbox
        className={classes.check}
        checked={selected}
        onChange={() => undefined}
        onClick={(event) => onToggle(event.shiftKey)}
        aria-label={t('files.selectFile', { name: current.name })}
      />
      <div className={classes.file}>
        {item.reason === 'duplicate_deleted' ? (
          <span className={classes.name}>{current.name}</span>
        ) : (
          <UnstyledButton
            type="button"
            className={classes.name + ' ' + classes.viewName}
            data-view-path={currentPath(item)}
            title={currentPath(item)}
            aria-label={t('viewer.open', { name: current.name })}
            onClick={onView}
          >
            {current.name}
          </UnstyledButton>
        )}
        {previousName === null ? null : (
          <span className={classes.renamed} title={item.path}>
            <IconArrowBackUp size={14} aria-hidden />
            <span>{t('files.previousName', { name: previousName })}</span>
          </span>
        )}
        {folderChanged ? (
          <>
            <span className={classes.folderChange} title={original.directory}>
              <span className={classes.folderLabel}>{t('files.oldFolder')}</span>
              <span className={classes.folderPath}>{folderText(original.directory)}</span>
            </span>
            <span className={classes.folderChange} title={current.directory}>
              <span className={classes.folderLabel}>{t('files.newFolder')}</span>
              <span className={classes.folderPath}>{folderText(current.directory)}</span>
            </span>
          </>
        ) : current.directory === '' ? null : (
          <span className={classes.directory} title={current.directory}>
            {current.directory}
          </span>
        )}
        {links.map((link) => (
          <span key={link} className={classes.folderChange} title={link}>
            <span className={classes.folderLabel}>{t('files.linkedAs')}</span>
            <span className={classes.folderPath}>{`/${link}`}</span>
          </span>
        ))}
      </div>
      <div className={classes.outcome}>
        <ItemStatusBadge status={item.status} kind={kind} />
        {item.reason ? <span className={classes.reason}>{reasonLabel(t, item.reason)}</span> : null}
        {kind === 'tag' && updatedFields.length > 0 ? (
          <span className={classes.muted}>
            {t('files.updatedFields')}{' · '}{updatedFields.map(tagResultField).join(', ')}
          </span>
        ) : null}
        {item.missing.length > 0 ? (
          <span className={classes.missing}>
            {kind === 'tag' ? <span className={classes.muted}>{t('files.remainingFields')}</span> : null}
            {item.missing.map((field) => (
              <span key={field} className={classes.missingField}>
                {kind === 'tag'
                  ? tagResultField(field)
                  : t('files.missingField', { field: tagFieldLabel(t, field) })}
              </span>
            ))}
          </span>
        ) : null}
      </div>
      <div className={classes.media}>
        {!hasMetadata(media) || media === null ? (
          <span className={classes.muted}>{t('files.noTags')}</span>
        ) : (
          <>
            {artistAndTitle === '' ? null : <span className={classes.mediaTitle}>{artistAndTitle}</span>}
            {albumDetails === '' ? null : <span className={classes.muted}>{albumDetails}</span>}
            <span className={classes.muted}>
              {[
                media.has_cover ? t('files.cover') : null,
                media.lyrics_bytes === null || media.lyrics_bytes === undefined
                  ? null
                  : t('files.lyrics', { size: format.bytes(media.lyrics_bytes) }),
              ]
                .filter((part) => part !== null)
                .join(' · ')}
            </span>
          </>
        )}
      </div>
    </div>
  );
}
