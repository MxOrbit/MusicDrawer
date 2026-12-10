import { Anchor, Container, Group, Text, Title } from '@mantine/core';
import { IconChevronDown, IconChevronRight } from '@tabler/icons-react';
import { useCallback, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useJob } from '../features/jobs/queries';
import { JobDetail } from '../features/jobs/JobDetail';
import { JobStream } from '../features/jobs/JobStreams';
import { JobQueue } from '../features/jobs/JobQueue';
import { NewJobPanel } from '../features/jobs/NewJobPanel';
import { BulkEditModal } from '../features/refinement/SelectionEditor';
import { EditSubmitted } from '../features/refinement/submitted';
import { LibraryFiles } from '../features/library/LibraryFiles';
import { ViewerModal } from '../features/viewer/ViewerModal';
import { SourcesPanel } from '../features/sources/SourcesPanel';
import { isJobActive } from '../api/types';
import classes from './App.module.css';
import { LanguageSwitch } from './LanguageSwitch';
import { ThemeSwitch } from './ThemeSwitch';
import { useQueryParam, useQueryParamsUpdater } from './useQueryParam';

function SelectedJobStream({ jobId }: { jobId: string }) {
  const job = useJob(jobId);
  return job.data !== undefined && isJobActive(job.data) ? <JobStream jobId={jobId} /> : null;
}

const SOURCES_VIEW = 'sources';

export function App() {
  const { t } = useTranslation();
  const [jobId] = useQueryParam('job');
  const [view, setView] = useQueryParam('view');
  const updateParams = useQueryParamsUpdater();
  const [focusJobId, setFocusJobId] = useState<string | null>(null);
  const clearFocusRequest = useCallback(() => setFocusJobId(null), []);
  const showingSources = view === SOURCES_VIEW;
  const [directory, setDirectory] = useState('');
  const [composerOpen, setComposerOpen] = useState(false);
  const [editing, setEditing] = useState<readonly string[]>([]);
  const [justSaved, setJustSaved] = useState<string | null>(null);
  function openLibrary() {
    updateParams({ job: null, reason: null, view: null });
  }
  function openJob(id: string) {
    setComposerOpen(false);
    setFocusJobId(id);
    updateParams({ job: id, view: null, ...(jobId !== id ? { reason: null } : {}) });
  }

  return (
    <EditSubmitted.Provider value={setJustSaved}>
      <a className="skip-link" href="#main">
        {t('app.skipToContent')}
      </a>
      <header className={classes.header}>
        <Container size="xl">
          <div className={classes.bar}>
            <div className={classes.barTop}>
              <Title order={1} className={classes.wordmark}>
                {t('app.name')}
              </Title>
              <div className={classes.queue}>
                <JobQueue selectedId={jobId} onSelect={openJob} />
              </div>
              <div className={classes.language}>
                <LanguageSwitch />
              </div>
            </div>
            <div className={classes.barBottom}>
              <nav aria-label={t('nav.label')} className={classes.nav}>
                <button
                  type="button"
                  className={classes.navLink}
                  aria-current={showingSources ? undefined : 'page'}
                  onClick={() => setView(null)}
                >
                  {t('nav.jobs')}
                </button>
                <button
                  type="button"
                  className={classes.navLink}
                  aria-current={showingSources ? 'page' : undefined}
                  onClick={() => setView(SOURCES_VIEW)}
                >
                  {t('nav.sources')}
                </button>
              </nav>
              <div className={classes.theme}>
                <ThemeSwitch />
              </div>
            </div>
          </div>
        </Container>
      </header>
      <Container size="xl" component="main" id="main" className={classes.main} tabIndex={-1}>
        {justSaved && <Group gap="sm" role="status" mb="sm">
          <Text size="sm">{t('refinement.submitted')}</Text>
          <Anchor component="button" size="sm" onClick={() => {openJob(justSaved);setJustSaved(null);}}>{t('refinement.viewJob')}</Anchor>
        </Group>}
        {showingSources ? (
          <SourcesPanel onJobStarted={(job) => openJob(job.id)} />
        ) : (
          <div className={classes.layout}>
            <div className={classes.newJob} data-collapsible={jobId ? true : undefined} data-expanded={composerOpen || undefined}>
              {jobId && (
                <button
                  type="button"
                  className={classes.composerToggle}
                  aria-expanded={composerOpen}
                  aria-controls="job-composer"
                  onClick={() => setComposerOpen(open => !open)}
                >
                  {composerOpen ? <IconChevronDown size={16} /> : <IconChevronRight size={16} />}
                  {t('newJob.heading')}
                </button>
              )}
              <div id="job-composer" className={classes.composerBody}>
                <NewJobPanel
                  onCreated={job => openJob(job.id)}
                  directory={directory}
                  onDirectoryChange={setDirectory}
                  onShowFiles={jobId ? openLibrary : undefined}
                />
              </div>
            </div>
            <div className={classes.detail}>
              {jobId === null ? (
                <LibraryFiles directory={directory} onEditFiles={setEditing} />
              ) : (
                <>
                  <SelectedJobStream jobId={jobId} />
                  <JobDetail
                    jobId={jobId}
                    focusRequested={focusJobId === jobId}
                    onFocused={clearFocusRequest}
                    onJobCreated={(job) => openJob(job.id)}
                    onEditFiles={setEditing}
                  />
                </>
              )}
            </div>
          </div>
        )}
        {editing.length === 1 && <ViewerModal path={editing[0] ?? null} initialMode="edit" onClose={() => setEditing([])} />}
        {editing.length > 1 && <BulkEditModal paths={editing} onClose={() => setEditing([])} />}
      </Container>
    </EditSubmitted.Provider>
  );
}
