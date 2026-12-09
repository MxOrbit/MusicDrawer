import { Container, Group, Title } from '@mantine/core';
import { useCallback, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useJob } from '../features/jobs/queries';
import { JobDetail } from '../features/jobs/JobDetail';
import { JobStream } from '../features/jobs/JobStreams';
import { NewJobPanel } from '../features/jobs/NewJobPanel';
import { RecentJobs } from '../features/jobs/RecentJobs';
import { isJobActive } from '../api/types';
import classes from './App.module.css';
import { ThemeSwitch } from './ThemeSwitch';
import { useQueryParam } from './useQueryParam';

function SelectedJobStream({ jobId }: { jobId: string }) {
  const job = useJob(jobId);
  return job.data !== undefined && isJobActive(job.data) ? <JobStream jobId={jobId} /> : null;
}

export function App() {
  const { t } = useTranslation();
  const [jobId, setJobId] = useQueryParam('job');
  const [focusJobId, setFocusJobId] = useState<string | null>(null);
  const clearFocusRequest = useCallback(() => setFocusJobId(null), []);

  function openJob(id: string) {
    setFocusJobId(id);
    setJobId(id);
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
            <ThemeSwitch />
          </Group>
        </Container>
      </header>
      <Container size="xl" component="main" id="main" className={classes.main} tabIndex={-1}>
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
                  onTagJobCreated={(job) => openJob(job.id)}
                />
              </>
            )}
          </div>
          <div className={classes.recent}>
            <RecentJobs selectedId={jobId} onSelect={(job) => openJob(job.id)} />
          </div>
        </div>
      </Container>
    </>
  );
}
