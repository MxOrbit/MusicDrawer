import type { Job, WorkflowStepSummary } from '../../api/types';
import { CancelActions } from './CancelActions';

export function JobCancelButton({ job, step }: { job: Job; step?: WorkflowStepSummary }) {
  return <CancelActions job={job} steps={step ? [step] : undefined} workflow={false} />;
}
