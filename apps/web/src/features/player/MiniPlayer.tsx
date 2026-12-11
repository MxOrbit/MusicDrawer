import { ActionIcon, Anchor } from '@mantine/core';
import { IconPlayerPause, IconPlayerPlay, IconX } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { usePlayer } from './PlayerContext';
import classes from './Player.module.css';

/** Shows the track that is playing while the inspector shows something else. */
export function MiniPlayer({ hidden, onShow }: { hidden: boolean; onShow: (fileId: string) => void }) {
  const { t } = useTranslation();
  const player = usePlayer();
  const track = player.track;
  if (track === null || hidden) return null;
  return (
    <div className={classes.mini} role="region" aria-label={t('player.mini')}>
      <ActionIcon
        variant="subtle"
        aria-label={player.playing ? t('player.pause', { name: track.name }) : t('player.play', { name: track.name })}
        onClick={() => player.toggle(track)}
      >
        {player.playing ? <IconPlayerPause size={16} aria-hidden /> : <IconPlayerPlay size={16} aria-hidden />}
      </ActionIcon>
      <span className={classes.miniTitle} title={track.name}>{track.name}</span>
      <Anchor component="button" type="button" size="xs" onClick={() => onShow(track.fileId)}>{t('player.show')}</Anchor>
      <ActionIcon variant="subtle" color="gray" aria-label={t('player.close')} onClick={player.stop}>
        <IconX size={14} aria-hidden />
      </ActionIcon>
      <progress className={classes.progress} aria-hidden max={Math.max(player.duration, 1)} value={player.position} />
    </div>
  );
}
