import { Container, Group, Title } from '@mantine/core';
import { useCallback, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useJob } from '../features/jobs/queries';
import { JobDetail } from '../features/jobs/JobDetail';
import { JobStream } from '../features/jobs/JobStreams';
import { NewJobPanel } from '../features/jobs/NewJobPanel';
import { RecentJobs } from '../features/jobs/RecentJobs';
import { SourcesPanel } from '../features/sources/SourcesPanel';
import { isJobActive } from '../api/types';
import classes from './App.module.css';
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

  function openJob(id: string) {
    setFocusJobId(id);
    updateParams({ job: id, view: null });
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
            <ThemeSwitch />
          </Group>
        </Container>
      </header>
      <Container size="xl" component="main" id="main" className={classes.main} tabIndex={-1}>
        {showingSources ? (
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
