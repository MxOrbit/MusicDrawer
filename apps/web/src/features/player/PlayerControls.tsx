import { ActionIcon, Slider, Text } from '@mantine/core';
import { IconPlayerPause, IconPlayerPlay } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { useFormatters } from '../../i18n/format';
import { usePlayer, type Track } from './PlayerContext';
import classes from './Player.module.css';

/** Play, pause and seek for one file. Other files keep playing until the user starts this one. */
export function PlayerControls({ track }: { track: Track }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const player = usePlayer();
  const current = player.track?.fileId === track.fileId && player.track.revision === track.revision;
  const playing = current && player.playing;
  const duration = current ? player.duration : 0;

  return (
    <div className={classes.controls}>
      <ActionIcon
        size="lg"
        radius="xl"
        variant="filled"
        aria-label={playing ? t('player.pause', { name: track.name }) : t('player.play', { name: track.name })}
        onClick={() => player.toggle(track)}
      >
        {playing ? <IconPlayerPause size={18} aria-hidden /> : <IconPlayerPlay size={18} aria-hidden />}
      </ActionIcon>
      <Slider
        className={classes.seek}
        classNames={{ label: classes.time }}
        size="sm"
        min={0}
        max={Math.max(duration, 1)}
        step={1}
        value={current ? Math.min(player.position, Math.max(duration, 1)) : 0}
        disabled={!current || duration === 0}
        label={(value) => format.duration(value * 1000)}
        aria-label={t('player.seek')}
        onChange={player.seek}
      />
      <Text size="xs" c="dimmed" className={classes.time}>
        {current ? format.duration(player.position * 1000) : '0:00'}
        {duration > 0 ? ` / ${format.duration(duration * 1000)}` : ''}
      </Text>
      {current && player.failed ? <Text size="xs" c="red" role="alert">{t('viewer.playFailed')}</Text> : null}
    </div>
  );
}
