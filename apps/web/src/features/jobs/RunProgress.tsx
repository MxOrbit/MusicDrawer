import { Text } from '@mantine/core';
import { motion } from 'motion/react';
import { useTranslation } from 'react-i18next';
import type { JobStage } from '../../api/types';
import { AnimatedNumber, useAnimatedValue } from '../../app/AnimatedNumber';
import { useReducedUiMotion } from '../../app/motion';
import { useFormatters } from '../../i18n/format';
import classes from './JobRunStatus.module.css';

const sweepStart = { x: '-100%' };
const sweepEnd = { x: '300%' };
const sweepTransition = { type: 'tween', duration: 1.6, ease: 'easeInOut', repeat: Infinity } as const;

function DeterminateFill({ ratio, immediate }: { ratio: number; immediate: boolean }) {
  const scaleX = useAnimatedValue(ratio, immediate);
  if (immediate) {
    // Commit the static transform together with the progressbar's accessible value.
    return <div className={classes.progressFill} style={{ transform: `scaleX(${ratio})` }} aria-hidden="true" />;
  }
  return <motion.div className={classes.progressFill} style={{ scaleX }} aria-hidden="true" />;
}

function estimatedSeconds({ state, elapsed_ms, completed, total, units_per_second }: JobStage) {
  if (state !== 'active' || elapsed_ms < 5000) return null;
  if (completed == null || completed <= 0 || total == null || completed >= total) return null;
  if (units_per_second == null || units_per_second <= 0) return null;
  const seconds = (total - completed) / units_per_second;
  return Number.isFinite(seconds) && seconds > 0 ? seconds : null;
}

function StageProgress({ stage, compact, cancelling, running }: {
  stage: JobStage;
  compact: boolean;
  cancelling: boolean;
  running: boolean;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  const reduced = useReducedUiMotion();
  const { phase, state, completed, total, elapsed_ms, units_per_second } = stage;
  const name = t(`runProgress.phase.${phase}`, { defaultValue: phase });
  const stateLabel = t(`jobStatus.${state === 'active' ? 'running' : state}`);
  const progress = completed != null && total != null && total > 0
    ? { current: Math.min(Math.max(0, completed), total), total }
    : undefined;
  const immediate = state !== 'active' || cancelling || reduced;
  const reserveEstimate = !compact && progress != null && progress.total > 1 && state !== 'finished';
  const remaining = running && !compact && !cancelling ? estimatedSeconds(stage) : null;
  const count = completed ?? total;
  const formatStageCount = (value: number) => {
    if (completed == null) return t('runProgress.total', { count: Math.round(value) });
    const confirmed = format.number(Math.round(value));
    const quantity = total == null ? confirmed : `${confirmed} / ${format.number(total)}`;
    return t('runProgress.confirmed', { quantity });
  };
  const size = compact ? 'xs' : 'sm';
  let fill;
  if (progress) {
    fill = <DeterminateFill ratio={progress.current / progress.total} immediate={immediate} />;
  } else if (immediate) {
    fill = <div className={`${classes.progressFill} ${classes.progressStatic}`} aria-hidden="true" />;
  } else {
    fill = (
      <motion.div
        className={`${classes.progressFill} ${classes.progressSweep}`}
        initial={sweepStart}
        animate={sweepEnd}
        transition={sweepTransition}
        aria-hidden="true"
      />
    );
  }

  return (
    <li className={classes.stage} data-state={state}>
      <div className={classes.stageHeading}>
        <Text component="span" size={size} fw={600}>{name}</Text>
        <Text component="span" size="xs" className={classes.stageState}>{stateLabel}</Text>
      </div>
      <div className={`${classes.stageMetrics} live-value`}>
        {count === null ? null : (
          <Text component="span" size={size} fw={500}>
            <AnimatedNumber
              key={completed == null ? 'total' : 'completed'}
              value={count}
              format={formatStageCount}
              immediate={immediate}
            />
          </Text>
        )}
        <Text component="span" size="xs" c="dimmed">
          <AnimatedNumber
            value={elapsed_ms}
            format={(ms) => t('runProgress.elapsed', { time: format.duration(ms) })}
            immediate={immediate}
          />
        </Text>
        {(reserveEstimate || (!compact && units_per_second != null)) && (
          <Text component="span" size="xs" c="dimmed" className={reserveEstimate ? classes.rate : undefined}>
            {units_per_second != null && (
              <AnimatedNumber
                value={units_per_second}
                format={(rate) => t('runProgress.rate', { rate })}
                immediate={immediate}
              />
            )}
          </Text>
        )}
        {reserveEstimate && (
          <Text component="span" size="xs" c="dimmed" className={classes.estimate}>
            {remaining != null && (
              remaining < 1 ? t('runProgress.almostDone') : t('runProgress.remaining', { time: format.remainingTime(remaining) })
            )}
          </Text>
        )}
      </div>
      {state !== 'finished' && total !== 0 ? (
        <div
          className={classes.progressTrack}
          role="progressbar"
          aria-label={name}
          aria-valuetext={count === null ? stateLabel : `${formatStageCount(count)} · ${stateLabel}`}
          aria-valuemin={progress ? 0 : undefined}
          aria-valuenow={progress?.current}
          aria-valuemax={progress?.total}
        >
          {progress || state === 'active' ? fill : null}
        </div>
      ) : null}
    </li>
  );
}

export function RunProgress({ stages, compact = false, running = true }: {
  stages: readonly JobStage[];
  compact?: boolean;
  running?: boolean;
}) {
  const { t } = useTranslation();
  if (stages.length === 0) return null;
  const cancelling = stages.some(({ phase, state }) => phase === 'cancelling' && state !== 'finished');
  return (
    <ul className={classes.runProgress} data-compact={compact || undefined} aria-label={t('history.progress')}>
      {stages.map((stage) => (
        <StageProgress key={stage.phase} stage={stage} compact={compact} cancelling={cancelling} running={running} />
      ))}
    </ul>
  );
}
