import { Alert, Button, Loader, Menu, Text } from '@mantine/core';
import { IconChevronDown, IconFolder, IconFolderSearch } from '@tabler/icons-react';
import { useEffect, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { Link, useNavigate, useSearchParams } from 'react-router';
import { isJobActive, type ConsoleJobKind } from '../../api/types';
import { CONSOLE_VIEW, useViewState } from '../console/viewStore';
import { FileBrowser } from '../files/FileBrowser';
import { runStatusLabel } from '../jobs/labels';
import { useCreateJob, useJobs } from '../jobs/queries';
import { pathSegments } from '../library/paths';
import { libraryHref } from '../shell/FolderTree';
import { useFolderLabel } from '../shell/labels';
import { useShell } from '../shell/ShellContext';
import classes from './Page.module.css';

const RUNNABLE: readonly ConsoleJobKind[] = ['scan', 'tag', 'archive_music', 'find_duplicates', 'cleanup_scan'];

const covers = (jobDirectory: string, directory: string) => jobDirectory === '' || directory === jobDirectory || directory.startsWith(`${jobDirectory}/`);

/** The files of the library, one folder at a time. */
export function LibraryPage() {
  const { t } = useTranslation();
  const folderLabel = useFolderLabel();
  const navigate = useNavigate();
  const [params] = useSearchParams();
  const [state, update, ] = useViewState(CONSOLE_VIEW);
  const { open, announce, jobStarted } = useShell();
  const jobs = useJobs();
  const dirParam = params.get('dir');
  // A bare address returns to the folder the console showed last, so the first render already asks for its rows.
  const directory = dirParam ?? state.directory;

  // A different folder starts at the top of its list. The first render keeps the saved scroll position.
  const shownDirectory = useRef(directory);
  useEffect(() => {
    if (shownDirectory.current !== directory) {
      shownDirectory.current = directory;
      window.scrollTo(0, 0);
    }
  }, [directory]);

  useEffect(() => {
    if (state.directory !== directory) {
      update({ directory });
    }
  }, [directory, state.directory, update]);

  // Make the address say which folder this is, without changing what is shown.
  useEffect(() => {
    if (dirParam === null && directory !== '') {
      navigate(libraryHref(directory) + (params.has('file') ? `&file=${encodeURIComponent(params.get('file') as string)}` : ''), { replace: true });
    }
    // Only the address changes. Nothing else may react to it.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const scan = useCreateJob((job) => {
    announce(t('inspector.started', { kind: t('jobKind.scan') }));
    jobStarted(job);
  });
  const scans = jobs.data?.filter((job) => job.kind === 'scan' && job.selected_count == null);
  const scanning = scans?.find((job) => isJobActive(job) && covers(job.directory, directory));
  const lastScan = scans?.find((job) => !isJobActive(job) && job.directory === directory);
  const scanNotice = scanning ?? (lastScan && lastScan.id === scan.data?.id
    && (lastScan.result !== 'succeeded' || lastScan.skipped > 0) ? lastScan : undefined);
  const segments = pathSegments(directory);

  return (
    <div className={classes.page}>
      <div className={classes.header}>
        <nav aria-label={t('directoryPicker.breadcrumbs')}>
          <ol className={classes.crumbs}>
            <li>
              <Link className={classes.crumb} to={libraryHref('')} aria-current={directory === '' ? 'page' : undefined}>{t('nav.library')}</Link>
            </li>
            {segments.map((segment, index) => (
              <li key={segment.path}>
                <Link className={classes.crumb} to={libraryHref(segment.path)} aria-current={index === segments.length - 1 ? 'page' : undefined}>
                  {segment.name}
                </Link>
              </li>
            ))}
          </ol>
        </nav>
        <div className={classes.actions}>
          <Menu position="bottom-end" withinPortal>
            <Menu.Target>
              <Button variant="default" leftSection={<IconFolder size={16} aria-hidden />} rightSection={<IconChevronDown size={14} aria-hidden />}>
                {t('library.run')}
              </Button>
            </Menu.Target>
            <Menu.Dropdown>
              {RUNNABLE.map((kind) => (
                <Menu.Item key={kind} onClick={() => open({ mode: 'action', kind, target: { kind: 'folder', directory } })}>
                  {t(kind === 'archive_music' ? 'musicArchive.title' : `jobKind.${kind}`)}
                </Menu.Item>
              ))}
            </Menu.Dropdown>
          </Menu>
        </div>
      </div>

      {scanNotice ? (
        <div className={classes.notice} role="status">
          {scanning && <Loader size="xs" />}
          <Text size="sm">
            {scanNotice.state === 'running' ? t('library.scanRunning') : `${t('jobKind.scan')} · ${runStatusLabel(t, scanNotice)}`}
          </Text>
          <Button component={Link} to={`/jobs/${encodeURIComponent(scanNotice.id)}`} size="compact-sm" variant="subtle">{t('library.viewScan')}</Button>
        </div>
      ) : null}
      {scan.isError ? <Alert color="red" role="alert">{t('newJob.failed')}</Alert> : null}

      <FileBrowser
        view={CONSOLE_VIEW}
        source={{ kind: 'library' }}
        directory={directory}
        searchLabel={t('libraryFiles.search')}
        emptyState={scanning ? null : (
          <div className={classes.startScan}>
            <IconFolderSearch className={classes.folderIcon} size={40} stroke={1.5} aria-hidden />
            <h2 className={classes.title}>
              {t(lastScan ? 'library.emptyAfterScan' : 'library.neverScanned', { folder: folderLabel(directory) })}
            </h2>
            <Text size="sm" c="dimmed">{t(lastScan ? 'library.checkFolder' : 'newJob.kindDescription.scan')}</Text>
            <div className={classes.emptyActions}>
              <Button loading={scan.isPending} onClick={() => scan.mutate({ kind: 'scan', directory })}>{t('library.scanFolder')}</Button>
              {lastScan && !scanNotice && (
                <Button component={Link} variant="default" to={`/jobs/${encodeURIComponent(lastScan.id)}`}>{t('library.viewScan')}</Button>
              )}
            </div>
          </div>
        )}
      />
    </div>
  );
}
