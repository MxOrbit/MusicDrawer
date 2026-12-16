import { useTranslation } from 'react-i18next';
import type { Job, JobOrigin } from '../../api/types';
import { sourceFolderLabel } from './labels';

interface OriginLabelProps {
  origin: JobOrigin;
  /** The job folder, which is the folder of the source that started the job. */
  directory: Job['directory'];
}

/** Names what started a job and the source folder it ran on, without looking the source up. */
export function OriginLabel({ origin, directory }: OriginLabelProps) {
  const { t } = useTranslation();
  return <>{t('origin.detail', {
    plan: origin.plan_name, trigger: t(`origin.trigger.${origin.trigger}`), source: sourceFolderLabel(t, directory),
  })}</>;
}
