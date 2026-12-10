import { Container, Group, Title } from '@mantine/core';
import { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useJob } from '../features/jobs/queries';
import { JobDetail } from '../features/jobs/JobDetail';
import { JobStream } from '../features/jobs/JobStreams';
import { NewJobPanel } from '../features/jobs/NewJobPanel';
import { RecentJobs } from '../features/jobs/RecentJobs';
import { EditTagsPage, type EditorRequest } from '../features/refinement/EditTagsPage';
import { SourcesPanel } from '../features/sources/SourcesPanel';
import { isJobActive, type Job } from '../api/types';
import classes from './App.module.css';
import { LanguageSwitch } from './LanguageSwitch';
import { ThemeSwitch } from './ThemeSwitch';
import { useQueryParam, useQueryParamsUpdater } from './useQueryParam';

function SelectedJobStream({ jobId }: { jobId: string }) {
  const job = useJob(jobId);
  return job.data !== undefined && isJobActive(job.data) ? <JobStream jobId={jobId} /> : null;
}

const SOURCES_VIEW = 'sources';
const EDIT_VIEW = 'edit';

export function App() {
  const { t } = useTranslation();
  const [jobId] = useQueryParam('job');
  const [view, setView] = useQueryParam('view');
  const updateParams = useQueryParamsUpdater();
  const [focusJobId, setFocusJobId] = useState<string | null>(null);
  const clearFocusRequest = useCallback(() => setFocusJobId(null), []);
  const showingSources = view === SOURCES_VIEW;
  const showingEditor = view === EDIT_VIEW;
  const [editor, setEditor] = useState<{ key: number; request: EditorRequest } | null>(() =>
    view === EDIT_VIEW ? { key: 1, request: { nonce: 1, paths: [] } } : null,
  );

  useEffect(() => {
    if (showingEditor) {
      setEditor((current) => current ?? { key: 1, request: { nonce: 1, paths: [] } });
    }
  }, [showingEditor]);

  function openJob(id: string) {
    setFocusJobId(id);
    updateParams({ job: id, view: null });
  }

  function openEditor(paths: readonly string[]) {
    setEditor((current) => ({
      key: current?.key ?? 1,
      request: { nonce: (current?.request.nonce ?? 0) + 1, paths },
    }));
    setView(EDIT_VIEW);
  }

  function finishEditing(job: Job) {
    setEditor(null);
    openJob(job.id);
  }

  return (
    <>
      <a className="skip-link" href="#main">
        {t('app.skipToContent')}
      </a>
      <header className={classes.header}>
        <Container size="xl">
          <Group justify="space-between" py="md">
            <Title order={1} className={classes.wordmark}>
              {t('app.name')}
            </Title>
            <nav aria-label={t('nav.label')} className={classes.nav}>
              <button
                type="button"
                className={classes.navLink}
                aria-current={showingSources || showingEditor ? undefined : 'page'}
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
              <button
                type="button"
                className={classes.navLink}
                aria-current={showingEditor ? 'page' : undefined}
                onClick={() => (editor === null ? openEditor([]) : setView(EDIT_VIEW))}
              >
                {t('nav.edit')}
              </button>
            </nav>
            <Group gap="xs">
              <LanguageSwitch />
              <ThemeSwitch />
            </Group>
          </Group>
        </Container>
      </header>
      <Container size="xl" component="main" id="main" className={classes.main} tabIndex={-1}>
        {editor === null ? null : (
          <div hidden={!showingEditor}>
            <EditTagsPage
              key={editor.key}
              request={editor.request}
              onBack={() => setView(null)}
              onSaved={finishEditing}
            />
          </div>
        )}
        {showingEditor ? null : showingSources ? (
          <SourcesPanel onJobStarted={(job) => openJob(job.id)} />
        ) : (
          <div className={classes.layout}>
            <div className={classes.newJob}>
              <NewJobPanel onCreated={(job) => openJob(job.id)} />
            </div>
            <div className={classes.detail}>
              {jobId === null ? (
                <p className={classes.placeholder}>{t('detail.empty')}</p>
              ) : (
                <>
                  <SelectedJobStream jobId={jobId} />
                  <JobDetail
                    jobId={jobId}
                    focusRequested={focusJobId === jobId}
                    onFocused={clearFocusRequest}
                    onJobCreated={(job) => openJob(job.id)}
                    onEditFiles={openEditor}
                  />
                </>
              )}
            </div>
            <div className={classes.recent}>
              <RecentJobs selectedId={jobId} onSelect={(job) => openJob(job.id)} />
            </div>
          </div>
        )}
      </Container>
    </>
  );
}
