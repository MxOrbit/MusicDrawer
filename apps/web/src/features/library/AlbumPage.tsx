import { Alert, Button, Group, Loader, Menu, Text, Title } from '@mantine/core';
import { IconArrowLeft, IconChevronDown, IconPlayerPlay, IconTrash } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link, useLocation, useNavigate, useNavigationType, useParams, useSearchParams } from 'react-router';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { components } from '../../api/schema';
import type { FileJobKind, FileRecord } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { useViewStore } from '../console/viewStore';
import { useCopyPaths } from '../files/copy';
import { consoleRow } from '../files/model';
import { libraryKeys } from '../files/queries';
import page from '../pages/Page.module.css';
import { libraryHref } from '../shell/FolderTree';
import { useShell } from '../shell/ShellContext';
import { albumHref, plainLinkClick, type AlbumLocationState } from './albumLocation';
import { splitFilePath } from './paths';
import classes from './AlbumPage.module.css';

const ALBUM_JOBS: readonly FileJobKind[] = ['tag', 'archive_music', 'find_duplicates'];

function groupDiscs({ tracks, positions }: components['schemas']['LibraryAlbum']) {
  const discs = new Map<number | null, FileRecord[]>();
  for (const track of tracks) {
    const disc = positions[track.id]?.disc ?? null;
    const group = discs.get(disc) ?? [];
    group.push(track);
    discs.set(disc, group);
  }
  // The server has already sorted the tracks within a disc using the album's tag evidence.
  return [...discs].sort(([a], [b]) => (a ?? Infinity) - (b ?? Infinity)).map(([disc, tracks]) => ({ disc, tracks }));
}

export function AlbumPage() {
  const { trackId = '' } = useParams();
  return <Album key={trackId} trackId={trackId} />;
}

function Album({ trackId }: { trackId: string }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const api = useApi();
  const store = useViewStore();
  const navigate = useNavigate();
  const location = useLocation();
  const navigationType = useNavigationType();
  const [params] = useSearchParams();
  const { open, close, request, previewLibraryDeletion, announce } = useShell();
  const { copy, dialog: copyDialog } = useCopyPaths(announce);
  const album = useQuery({
    queryKey: libraryKeys.album(trackId),
    queryFn: ({ signal }) => api.getAlbum(trackId, signal),
    retry: false,
  });
  const notFound = album.error instanceof ApiError && album.error.status === 404;
  const details = notFound ? undefined : album.data;
  const discs = useMemo(() => details ? groupDiscs(details) : [], [details]);
  const scope = useMemo(() => ({ ids: details?.tracks.map((track) => track.id) ?? [], hidden: 0, unavailable: 0 }), [details]);
  const albumPath = albumHref(trackId);
  const state = location.state as AlbumLocationState | null;
  const returnTo = typeof state?.libraryHref === 'string' && (state.libraryHref === '/' || state.libraryHref.startsWith('/?'))
    ? state.libraryHref : undefined;
  const trackEntry = state?.trackEntry === true;
  const fileId = params.get('file');
  const file = details?.tracks.find((track) => track.id === fileId);

  // The track inspector owns one history entry. Closing a directly opened inspector just cleans its URL.
  const openedFile = useRef<string | null>(null);
  useEffect(() => {
    const opened = openedFile.current;
    const showingFile = request?.mode === 'file' && request.rowKey === opened;
    if (fileId === null) {
      openedFile.current = null;
      if (showingFile) close();
      return;
    }
    if (!file || (opened === fileId && !showingFile)) {
      if (file || details || notFound) {
        if (trackEntry) void navigate(-1);
        else void navigate(albumPath, { replace: true, state: { libraryHref: returnTo } });
      }
      return;
    }
    if (opened !== fileId && (request === null || showingFile)) {
      openedFile.current = fileId;
      open({ mode: 'file', fileId, rowKey: fileId, row: consoleRow(file), focusOnOpen: true });
    }
  }, [fileId, file, details, notFound, request, open, close, navigate, albumPath, trackEntry, returnTo]);

  const originLink = useRef<HTMLAnchorElement>(null);
  const positioned = useRef(false);
  const view = `album.${trackId}`;
  const [savedOffset] = useState(() => navigationType === 'POP' ? store.readScroll(view, -1) : -1);
  useLayoutEffect(() => {
    if (positioned.current) return;
    if (!details) {
      window.scrollTo(0, 0);
      return;
    }
    positioned.current = true;
    const origin = originLink.current;
    if (savedOffset >= 0) window.scrollTo(0, savedOffset);
    else if (origin) origin.closest('li')?.scrollIntoView({ block: 'nearest' });
    else window.scrollTo(0, 0);
    if (fileId === null && savedOffset < 0) origin?.focus({ preventScroll: true });
  }, [details, fileId, savedOffset]);

  useLayoutEffect(() => {
    const save = () => {
      if (positioned.current) store.writeScroll(view, window.scrollY);
    };
    window.addEventListener('scroll', save, { passive: true });
    return () => window.removeEventListener('scroll', save);
  }, [store, view]);

  return (
    <div className={`${page.page} ${classes.page}`}>
      <Link
        className={page.back}
        to={returnTo ?? libraryHref('')}
        onClick={(event) => {
          if (returnTo && plainLinkClick(event)) {
            event.preventDefault();
            void navigate(trackEntry ? -2 : -1);
          }
        }}
      ><IconArrowLeft size={14} aria-hidden />{t('album.back')}</Link>
      {details ? (
        <>
          <header className={classes.header}>
            <div className={classes.identity}>
              <Title order={2} className={classes.title}><bdi>{details.title}</bdi></Title>
              {details.artist ? <Text size="sm"><bdi>{details.artist}</bdi></Text> : null}
              <Text size="xs" c="dimmed" ff="monospace"><bdi>{details.directory || t('directoryPicker.root')}</bdi></Text>
            </div>
            <Group gap="xs" className={classes.actions}>
              <Menu position="bottom-start" withinPortal>
                <Menu.Target>
                  <Button leftSection={<IconPlayerPlay size={16} aria-hidden />} rightSection={<IconChevronDown size={14} aria-hidden />}>
                    {t('album.run')}
                  </Button>
                </Menu.Target>
                <Menu.Dropdown>
                  <Menu.Item onClick={() => open({ mode: 'editor', request: { mode: 'bulk', fileIds: scope.ids }, scope })}>
                    {t('selection.editTagsMany')}
                  </Menu.Item>
                  <Menu.Item onClick={() => open({ mode: 'editor', request: { mode: 'release', fileIds: scope.ids }, scope })}>
                    {t('selection.matchRelease')}
                  </Menu.Item>
                  {ALBUM_JOBS.map((kind) => (
                    <Menu.Item key={kind} onClick={() => open({
                      mode: 'action', kind,
                      target: { kind: 'files', scope },
                    })}>
                      {t(kind === 'archive_music' ? 'musicArchive.title' : `jobKind.${kind}`)}
                    </Menu.Item>
                  ))}
                  <Menu.Item onClick={() => void copy(details.tracks.map((track) => track.path))}>
                    {t('selection.copyPaths')}
                  </Menu.Item>
                </Menu.Dropdown>
              </Menu>
              <Button
                variant="default"
                leftSection={<IconTrash size={16} aria-hidden />}
                aria-haspopup="dialog"
                onClick={(event) => previewLibraryDeletion({ kind: 'album', track_id: trackId }, event.currentTarget)}
              >{t('libraryDeletion.preview')}</Button>
            </Group>
          </header>
          {discs.map(({ disc, tracks }) => (
            <section className={classes.disc} key={disc ?? 'unnumbered'}>
              <Title order={3} size="h6" className={classes.discTitle}>
                {disc !== null ? t('album.disc', { number: format.number(disc) }) : t(discs.length === 1 ? 'album.tracks' : 'album.unknownDisc')}
              </Title>
              <ul className={classes.tracks}>
                {tracks.map((track) => {
                  const origin = track.id === trackId;
                  const nextParams = new URLSearchParams({ file: track.id });
                  const artist = track.media?.artist;
                  const number = details.positions[track.id]?.track ?? null;
                  return (
                    <li key={track.id} className={classes.track} data-origin={origin || undefined}>
                      <span className={classes.trackNumber}>{number === null ? null : format.number(number)}</span>
                      <div className={classes.trackText}>
                        <Link
                          ref={origin ? originLink : undefined}
                          to={`${albumPath}?${nextParams}`}
                          replace={fileId !== null}
                          state={{ libraryHref: returnTo, trackEntry: fileId === null || trackEntry ? true : undefined } satisfies AlbumLocationState}
                          className={classes.trackLink}
                          aria-current={origin || undefined}
                          onClick={(event) => {
                            if (plainLinkClick(event)) event.currentTarget.focus({ preventScroll: true });
                          }}
                        ><bdi>{track.media?.title || splitFilePath(track.path).name}</bdi></Link>
                        {artist && artist !== details.artist ? <Text size="xs" c="dimmed"><bdi>{artist}</bdi></Text> : null}
                      </div>
                      {origin ? <Text size="xs" className={classes.origin}>{t('album.origin')}</Text> : null}
                    </li>
                  );
                })}
              </ul>
            </section>
          ))}
        </>
      ) : album.isPending ? (
        <Group p="xl" justify="center" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group>
      ) : (
        <Alert color={notFound ? 'yellow' : 'red'} role="alert">
          <Group gap="xs" justify="space-between">
            <Text size="sm">{t(notFound ? 'album.notFound' : 'detail.loadFailed')}</Text>
            {notFound ? (
              <Button component={Link} to="/jobs" variant="default" size="compact-sm">{t('nav.history')}</Button>
            ) : (
              <Button variant="default" size="compact-sm" onClick={() => void album.refetch()}>{t('detail.retry')}</Button>
            )}
          </Group>
        </Alert>
      )}
      {copyDialog}
    </div>
  );
}
