import { Alert, Button, Checkbox, Group, Loader, Stack, Text, TextInput, Title, UnstyledButton } from '@mantine/core';
import { useDebouncedValue } from '@mantine/hooks';
import { IconSearch } from '@tabler/icons-react';
import { useInfiniteQuery } from '@tanstack/react-query';
import { useId, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ViewerModal } from '../viewer/ViewerModal';
import { splitFilePath } from './paths';
import classes from './LibraryFiles.module.css';

interface LibraryFilesProps {
  /** Root-relative folder. Empty selects the music root. */
  directory: string;
  onEditFiles: (paths: string[]) => void;
}

export function LibraryFiles({ directory, onEditFiles }: LibraryFilesProps) {
  const { t } = useTranslation();
  const api = useApi();
  const heading = useId();
  const [search, setSearch] = useState('');
  const [query] = useDebouncedValue(search.trim(), 250);
  const [selection, setSelection] = useState<ReadonlySet<string>>(() => new Set());
  const [viewing, setViewing] = useState<string | null>(null);
  const [selectProgress, setSelectProgress] = useState<number | null>(null);
  const [selectionFailed, setSelectionFailed] = useState(false);
  const selectController = useRef<AbortController | null>(null);

  useLayoutEffect(() => {
    setSelectProgress(null);
    setSelectionFailed(false);
    return () => {
      selectController.current?.abort();
      selectController.current = null;
    };
  }, [directory]);

  const listing = useInfiniteQuery({
    queryKey: ['library-files', directory, query],
    queryFn: ({ pageParam, signal }) => api.libraryFiles(directory, { q: query, after: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.has_more ? page.next_cursor ?? undefined : undefined,
    refetchOnWindowFocus: false,
    retry: false,
  });
  const paths = listing.data?.pages.flatMap((page) => page.files) ?? [];
  const loading = search.trim() !== query || listing.isPending;
  const selecting = selectProgress !== null;
  const showSelectionControls = (paths.length > 0 && !loading) || selection.size > 0 || selecting;

  function toggle(path: string) {
    setSelection((current) => {
      const paths = new Set(current);
      if (paths.has(path)) paths.delete(path);
      else paths.add(path);
      return paths;
    });
  }

  function cancelSelectAll() {
    selectController.current?.abort();
    selectController.current = null;
    setSelectProgress(null);
  }

  async function selectAllMatching() {
    if (selectController.current !== null) return;
    const controller = new AbortController();
    selectController.current = controller;
    setSelectProgress(0);
    setSelectionFailed(false);
    try {
      const matches = new Set<string>();
      const cursors = new Set<string>();
      let after: string | undefined;
      while (!controller.signal.aborted) {
        const page = await api.libraryFiles(directory, { q: query, after, limit: 200 }, controller.signal);
        if (controller.signal.aborted) return;
        for (const path of page.files) matches.add(path);
        setSelectProgress(matches.size);
        if (!page.has_more) {
          setSelection((current) => new Set([...current, ...matches]));
          return;
        }
        if (!page.next_cursor || cursors.has(page.next_cursor)) throw new Error('Invalid library page cursor');
        after = page.next_cursor;
        cursors.add(after);
      }
    } catch {
      if (!controller.signal.aborted) setSelectionFailed(true);
    } finally {
      if (selectController.current === controller) {
        selectController.current = null;
        setSelectProgress(null);
      }
    }
  }

  return (
    <section className={classes.panel} aria-labelledby={heading}>
      <Stack gap="md">
        <Title order={2} size="h4" id={heading}>{t('files.heading')}</Title>
        <TextInput
          leftSection={<IconSearch size={16} aria-hidden />}
          label={t('libraryFiles.search')}
          type="search"
          value={search}
          onChange={(event) => {
            const next = event.currentTarget.value;
            if (next.trim() !== search.trim()) {
              cancelSelectAll();
              setSelectionFailed(false);
            }
            setSearch(next);
          }}
        />
        {showSelectionControls ? (
          <Group justify="space-between" gap="xs">
            {(selecting || selection.size > 0) && <Text size="sm" role="status">
              {selecting ? t('selection.loading', { loaded: selectProgress }) : t('selection.summary', { count: selection.size })}
            </Text>}
            <Group gap="xs">
              {selecting ? (
                <Button variant="default" size="compact-sm" onClick={cancelSelectAll}>{t('selection.cancel')}</Button>
              ) : (
                <Button variant="default" size="compact-sm" disabled={loading || paths.length === 0} onClick={() => void selectAllMatching()}>
                  {t('selection.selectMatching')}
                </Button>
              )}
              {selection.size > 0 && <Button variant="subtle" size="compact-sm" onClick={() => {
                cancelSelectAll();
                setSelectionFailed(false);
                setSelection(new Set());
              }}>
                {t('selection.clear')}
              </Button>}
              {selection.size > 0 ? (
                <Button size="compact-sm" disabled={selecting} onClick={() => onEditFiles([...selection])}>
                  {t('refinement.editSelected', { count: selection.size })}
                </Button>
              ) : null}
            </Group>
          </Group>
        ) : null}
        {selectionFailed ? <Alert color="red" role="alert">{t('selection.failed')}</Alert> : null}

        {loading ? (
          <Group justify="center" p="md" role="status" aria-label={t('files.loadingMore')}><Loader size="sm" /></Group>
        ) : (
          <>
            {listing.isError ? (
              <Alert color="red" role="alert">
                <Group justify="space-between" gap="xs">
                  <Text size="sm">{t('files.loadFailed')}</Text>
                  <Button
                    size="compact-sm"
                    variant="default"
                    onClick={() => listing.isFetchNextPageError ? void listing.fetchNextPage() : void listing.refetch()}
                  >
                    {t('files.retry')}
                  </Button>
                </Group>
              </Alert>
            ) : null}
            {paths.length === 0 ? (
              listing.isError ? null : <Text size="sm" c="dimmed">{t('libraryFiles.empty')}</Text>
            ) : (
              <ul className={classes.list}>
                {paths.map((path) => {
                  const file = splitFilePath(path);
                  return (
                    <li className={classes.row} key={path}>
                      <Checkbox
                        aria-label={t('files.selectFile', { name: path })}
                        checked={selection.has(path)}
                        disabled={selecting}
                        onChange={() => toggle(path)}
                      />
                      <div className={classes.file}>
                        <UnstyledButton
                          className={classes.name}
                          aria-label={t('viewer.open', { name: path })}
                          aria-haspopup="dialog"
                          onClick={() => setViewing(path)}
                        >
                          <bdi>{file.name}</bdi>
                        </UnstyledButton>
                        <Text size="xs" c="dimmed" dir="auto">
                          {file.directory === '' ? t('directoryPicker.root') : file.directory}
                        </Text>
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
            {listing.hasNextPage && !listing.isFetchNextPageError ? (
              <Group justify="center">
                <Button variant="default" disabled={selecting} loading={listing.isFetchingNextPage} onClick={() => void listing.fetchNextPage()}>
                  {t('files.loadMore')}
                </Button>
              </Group>
            ) : null}
          </>
        )}
      </Stack>
      <ViewerModal path={viewing} onClose={() => setViewing(null)} />
    </section>
  );
}
