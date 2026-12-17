import { ActionIcon, Badge } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { IconFolders, IconListDetails, IconMenu2, IconRobot, IconX } from '@tabler/icons-react';
import { useQueryClient } from '@tanstack/react-query';
import { motion, useTransform } from 'motion/react';
import { useCallback, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { Link, NavLink, Outlet, useLocation, useMatch, useNavigate, useSearchParams } from 'react-router';
import { LanguageSwitch } from '../../app/LanguageSwitch';
import { ThemeSwitch } from '../../app/ThemeSwitch';
import type { Job } from '../../api/types';
import { useAnimatedValue } from '../../app/AnimatedNumber';
import { useLibraryEvents } from '../files/queries';
import { applyJobSnapshot } from '../jobs/queries';
import { useFormatters } from '../../i18n/format';
import { QueueProvider, useQueue } from '../queue/QueueProvider';
import { CONSOLE_VIEW, useViewStore } from '../console/viewStore';
import { LibraryDeletionModal } from '../library/LibraryDeletionModal';
import { MiniPlayer } from '../player/MiniPlayer';
import { PlayerProvider } from '../player/PlayerContext';
import { FolderTree } from './FolderTree';
import { Inspector } from './Inspector';
import { QueueSection } from './QueueSection';
import { ShellProvider, useShell } from './ShellContext';
import classes from './Shell.module.css';
import sidebar from './Sidebar.module.css';

/**
 * Publishes the height of the top bar as `--shell-top-bar-height` on the main area. The bar is hidden on a wide
 * screen, where its height is 0, so sticky page headers can sit directly below it at any width.
 */
function useTopBarHeight() {
  const mainRef = useRef<HTMLElement>(null);
  const topBarRef = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    const main = mainRef.current;
    const topBar = topBarRef.current;
    if (main === null || topBar === null) return undefined;
    const publish = () => main.style.setProperty('--shell-top-bar-height', `${topBar.getBoundingClientRect().height}px`);
    const observer = new ResizeObserver(publish);
    observer.observe(topBar);
    publish();
    return () => observer.disconnect();
  }, []);

  return { mainRef, topBarRef };
}

/** The folder the library page remembers. Only a change of the folder renders, so selecting files or typing a search leaves the folder tree alone. */
function useRememberedDirectory(): string {
  const store = useViewStore();
  const subscribe = useCallback((listener: () => void) => store.subscribe(CONSOLE_VIEW, listener), [store]);
  return useSyncExternalStore(subscribe, () => store.read(CONSOLE_VIEW).directory);
}

/** The persistent frame of the app. The sidebar, the queue and the inspector stay while pages change. */
export function Shell() {
  const queryClient = useQueryClient();
  const refreshJobs = useCallback((job: Job) => {
    applyJobSnapshot(queryClient, job);
  }, [queryClient]);
  return (
    <PlayerProvider>
      <ShellProvider onJobStarted={refreshJobs}>
        <QueueProvider><ShellFrame /></QueueProvider>
      </ShellProvider>
    </PlayerProvider>
  );
}

function ShellFrame() {
  const { t } = useTranslation();
  const format = useFormatters();
  const { mainRef, topBarRef } = useTopBarHeight();
  const location = useLocation();
  const navigate = useNavigate();
  const [params] = useSearchParams();
  const jobMatch = useMatch('/jobs/:id');
  const { request, announcement, close, deletionScope, closeLibraryDeletion, jobStarted } = useShell();
  useLibraryEvents();
  const [menuOpen, setMenuOpen] = useState(false);
  // Same breakpoint as the off-canvas sidebar in Sidebar.module.css.
  const narrow = useMediaQuery('(max-width: 63.99em)', undefined, { getInitialValueInEffect: false });
  const overlay = useMediaQuery('(max-width: 89.99em)', undefined, { getInitialValueInEffect: false });
  const inspectorOverlay = overlay && request !== null;
  const sidebarOpen = narrow && menuOpen && request === null;
  const drawerProgress = useAnimatedValue(sidebarOpen ? 1 : 0, !narrow);
  const sidebarX = useTransform(drawerProgress, (open) => `${(open - 1) * 100}%`);
  const menuButton = useRef<HTMLButtonElement>(null);
  const sidebarStart = useRef<HTMLAnchorElement>(null);
  const restoreMenuFocus = useRef(false);
  const { activeCount } = useQueue();
  const rememberedDirectory = useRememberedDirectory();
  // The same fallback as the library page, so the tree highlights the folder the list shows.
  const currentDirectory = location.pathname === '/' ? (params.get('dir') ?? rememberedDirectory) : null;
  const closeMenu = useCallback(() => {
    restoreMenuFocus.current = sidebarOpen;
    setMenuOpen(false);
  }, [sidebarOpen]);

  useEffect(() => setMenuOpen(false), [location.pathname]);
  useLayoutEffect(() => {
    if (request !== null) setMenuOpen(false);
    if (sidebarOpen) {
      sidebarStart.current?.focus({ preventScroll: true });
    } else if (restoreMenuFocus.current) {
      restoreMenuFocus.current = false;
      if (!inspectorOverlay) menuButton.current?.focus({ preventScroll: true });
    }
  }, [inspectorOverlay, request, sidebarOpen]);

  // A panel belongs to the page that opened it. Going to another page closes it, unless the new
  // address names the very file the panel shows, as when a scan opens a replacement in the library.
  const page = useRef(location.pathname);
  useEffect(() => {
    if (page.current !== location.pathname) {
      page.current = location.pathname;
      const showsAddressFile = request?.mode === 'file' && request.rowKey === params.get('file');
      if (!showsAddressFile) close();
      closeLibraryDeletion(false);
    }
  }, [location.pathname, close, closeLibraryDeletion, request, params]);

  return (
    <div className={classes.root}>
      <a className="skip-link" href="#main" inert={inspectorOverlay || sidebarOpen}>{t('app.skipToContent')}</a>
      <motion.aside
        id="shell-sidebar"
        className={sidebar.sidebar}
        data-open={sidebarOpen || undefined}
        inert={inspectorOverlay || (narrow && !sidebarOpen)}
        style={{ x: narrow ? sidebarX : 0 }}
        aria-label={t('app.name')}
        onKeyDown={(event) => {
          if (sidebarOpen && event.key === 'Escape' && !event.defaultPrevented
            && event.currentTarget.contains(event.target as Node)) {
            event.preventDefault();
            closeMenu();
          }
        }}
      >
        <h1 className={sidebar.brand}>
          <Link ref={sidebarStart} className={classes.brandLink} to="/" onClick={closeMenu}>{t('app.name')}</Link>
        </h1>
        {narrow ? (
          <ActionIcon className={sidebar.close} variant="subtle" aria-label={t('inspector.close')} onClick={closeMenu}>
            <IconX size={18} aria-hidden />
          </ActionIcon>
        ) : null}
        <section className={`${sidebar.section} ${sidebar.folders}`} aria-label={t('folders.label')}>
          <h2 className={sidebar.sectionTitle}>{t('folders.heading')}</h2>
          <FolderTree current={currentDirectory} onNavigate={closeMenu} />
        </section>
        <QueueSection selectedId={jobMatch?.params.id ?? null} onNavigate={closeMenu} />
        <nav className={sidebar.nav} aria-label={t('nav.label')}>
          <NavLink className={sidebar.navLink} to="/jobs" end onClick={closeMenu}>
            <IconListDetails size={16} aria-hidden />
            {t('nav.history')}
          </NavLink>
          <NavLink className={sidebar.navLink} to="/automation" onClick={closeMenu}>
            <IconRobot size={16} aria-hidden />
            {t('nav.sources')}
          </NavLink>
        </nav>
        <div className={sidebar.footer}>
          <div className={classes.mini}>
            <MiniPlayer hidden={request?.mode === 'file'} onShow={(fileId) => navigate(`/?file=${encodeURIComponent(fileId)}`)} />
          </div>
          <ThemeSwitch />
          <LanguageSwitch />
        </div>
      </motion.aside>
      <motion.div className={classes.scrim} data-open={sidebarOpen || undefined}
        style={{ opacity: drawerProgress }} onClick={closeMenu} aria-hidden />
      <main ref={mainRef} className={classes.main} id="main" tabIndex={-1} inert={inspectorOverlay || sidebarOpen}>
        <div ref={topBarRef} className={classes.topBar}>
          <ActionIcon
            ref={menuButton}
            id="shell-menu"
            variant="subtle"
            aria-label={t('shell.menu')}
            aria-expanded={sidebarOpen}
            aria-controls="shell-sidebar"
            onClick={sidebarOpen ? closeMenu : () => setMenuOpen(true)}
          >
            <IconMenu2 size={20} aria-hidden />
          </ActionIcon>
          <p className={classes.topTitle}>
            <Link className={classes.brandLink} to="/" onClick={closeMenu}>{t('app.name')}</Link>
          </p>
        </div>
        <Outlet />
      </main>
      <Inspector overlay={overlay} />
      {deletionScope ? <LibraryDeletionModal scope={deletionScope} onClose={closeLibraryDeletion} onQueued={jobStarted} /> : null}
      <div className={classes.miniMobile} inert={inspectorOverlay || sidebarOpen}>
        <MiniPlayer hidden={request?.mode === 'file'} onShow={(fileId) => navigate(`/?file=${encodeURIComponent(fileId)}`)} />
      </div>
      <nav className={classes.tabs} aria-label={t('shell.tabs')} inert={inspectorOverlay || sidebarOpen}>
        <NavLink className={classes.tab} to="/" end>
          <IconFolders size={20} aria-hidden />
          {t('nav.library')}
        </NavLink>
        <NavLink className={classes.tab} to="/jobs">
          <IconListDetails size={20} aria-hidden />
          <span>
            {t('nav.queue')}
            {activeCount > 0 ? <Badge ff="monospace" size="xs" ml={4} variant="filled" aria-label={t('queue.activeCount', { count: activeCount })}>{format.number(activeCount)}</Badge> : null}
          </span>
        </NavLink>
        <NavLink className={classes.tab} to="/automation">
          <IconRobot size={20} aria-hidden />
          {t('nav.sources')}
        </NavLink>
      </nav>
      <div role="status" aria-live="polite" className="visually-hidden">{announcement}</div>
    </div>
  );
}
