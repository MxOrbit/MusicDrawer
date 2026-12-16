import { Box, Text, VisuallyHidden } from '@mantine/core';
import type { CSSProperties } from 'react';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import classes from './JobRunStatus.module.css';

export function RunProgress({
  progress, status, compact = false,
}: { progress: Job['progress']; status: Job['status']; compact?: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const paused = progress?.paused === true || progress?.phase === 'cancelling' || status !== 'running';
  const total = progress?.total ?? 0;
  const completed = Math.max(0, progress?.completed ?? 0);
  const counted = total > 0 && progress?.completed != null;
  const current = Math.min(completed, total);
  const phase = progress?.phase ? t(`runProgress.phase.${progress.phase}`)
    : status === 'running' ? t('detail.processing') : t(`jobStatus.${status}`);
  const displayPhase = paused && progress?.phase !== 'cancelling' && status === 'running'
    ? t('runProgress.waiting') : phase;
  const detail = counted && current > 0
    ? t('runProgress.fraction', { completed: format.number(current), total: format.number(total), percent: format.percent(Math.floor(100 * current / total) / 100) })
    : total > 0 ? t('runProgress.total', { count: total })
      : completed > 0 ? t(progress?.phase === 'executing' ? 'queue.processed' : 'runProgress.count', { count: completed }) : undefined;
  const text = detail ? `${displayPhase} · ${detail}` : displayPhase;
  return (
    <Box className={classes.runProgress} data-compact={compact || undefined}>
      <div
        className={classes.progressTrack}
        data-counted={counted || undefined}
        data-paused={paused || undefined}
        role="progressbar"
        aria-label={t('history.progress')}
        aria-valuetext={text}
        aria-valuemin={counted ? 0 : undefined}
        aria-valuenow={counted ? current : undefined}
        aria-valuemax={counted ? total : undefined}
        style={{ '--progress-ratio': counted ? current / total : 0 } as CSSProperties}
      >
        <div className={classes.progressFill} />
      </div>
      <Text size={compact ? 'xs' : 'sm'} c="dimmed">
        {displayPhase}{detail && <> · <span className="live-value">{detail}</span></>}
      </Text>
      {compact ? null : <VisuallyHidden role="status">{displayPhase}</VisuallyHidden>}
    </Box>
  );
}
