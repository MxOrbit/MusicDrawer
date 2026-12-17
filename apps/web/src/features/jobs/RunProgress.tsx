import { Box, Text } from '@mantine/core';
import type { CSSProperties } from 'react';
import { useTranslation } from 'react-i18next';
import type { JobStage } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import classes from './JobRunStatus.module.css';

function StageProgress({ stage, compact }: { stage: JobStage; compact: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const { phase, state, completed, total, elapsed_ms, units_per_second } = stage;
  const name = t(`runProgress.phase.${phase}`, { defaultValue: phase });
  const stateLabel = t(`jobStatus.${state === 'active' ? 'running' : state}`);
  const counted = completed != null && total != null && total > 0;
  const current = counted ? Math.min(completed, total) : undefined;
  const ratio = current === undefined || total === null ? undefined : current / total;
  let count: string | null = null;
  if (completed != null) {
    const quantity = total == null ? format.number(completed) : `${format.number(completed)} / ${format.number(total)}`;
    count = t('runProgress.confirmed', { quantity });
  } else if (total != null) {
    count = t('runProgress.total', { count: total });
  }
  const size = compact ? 'xs' : 'sm';

  return (
    <li className={classes.stage} data-state={state}>
      <div className={classes.stageHeading}>
        <Text component="span" size={size} fw={600}>{name}</Text>
        <Text component="span" size="xs" className={classes.stageState}>{stateLabel}</Text>
      </div>
      <div className={`${classes.stageMetrics} live-value`}>
        {count === null ? null : <Text component="span" size={size} fw={500}>{count}</Text>}
        <Text component="span" size="xs" c="dimmed">{t('runProgress.elapsed', { time: format.duration(elapsed_ms) })}</Text>
        {units_per_second == null ? null : (
          <Text component="span" size="xs" c="dimmed">{t('runProgress.rate', { rate: units_per_second })}</Text>
        )}
      </div>
      {state !== 'finished' && total !== 0 ? (
        <Box
          className={classes.progressTrack}
          data-counted={counted || undefined}
          role="progressbar"
          aria-label={name}
          aria-valuetext={count === null ? stateLabel : `${count} · ${stateLabel}`}
          aria-valuemin={counted ? 0 : undefined}
          aria-valuenow={current}
          aria-valuemax={counted ? total : undefined}
          style={{ '--progress-ratio': ratio } as CSSProperties}
        >
          <div className={classes.progressFill} />
        </Box>
      ) : null}
    </li>
  );
}

export function RunProgress({ stages, compact = false }: { stages: readonly JobStage[]; compact?: boolean }) {
  const { t } = useTranslation();
  if (stages.length === 0) return null;
  return (
    <ul className={classes.runProgress} data-compact={compact || undefined} aria-label={t('history.progress')}>
      {stages.map((stage) => <StageProgress key={stage.phase} stage={stage} compact={compact} />)}
    </ul>
  );
}
