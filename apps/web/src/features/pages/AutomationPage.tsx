import { useNavigate } from 'react-router';
import { SourcesPanel } from '../sources/SourcesPanel';
import classes from './Page.module.css';

/** Folder Automation inside the shell. Starting a job from here shows that job. */
export function AutomationPage() {
  const navigate = useNavigate();
  return (
    <div className={classes.page}>
      <SourcesPanel onJobStarted={(job) => navigate(`/jobs/${encodeURIComponent(job.id)}`)} />
    </div>
  );
}
