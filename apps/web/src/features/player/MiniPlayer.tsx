import { ActionIcon, Anchor } from '@mantine/core';
import { IconX } from '@tabler/icons-react';
import { AnimatePresence, motion, useIsPresent } from 'motion/react';
import { useTranslation } from 'react-i18next';
import { useReducedUiMotion } from '../../app/motion';
import { usePlayer, type Track } from './PlayerContext';
import { PlaybackIcon } from './PlaybackIcon';
import classes from './Player.module.css';

/** Shows the track that is playing while the inspector shows something else. */
export function MiniPlayer({ hidden, onShow }: { hidden: boolean; onShow: (fileId: string) => void }) {
  const player = usePlayer();
  return (
    <AnimatePresence initial={false}>
      {player.track !== null && !hidden ? <MiniControls key="player" track={player.track} onShow={onShow} /> : null}
    </AnimatePresence>
  );
}

function MiniControls({ track, onShow }: { track: Track; onShow: (fileId: string) => void }) {
  const { t } = useTranslation();
  const player = usePlayer();
  const present = useIsPresent();
  const reduced = useReducedUiMotion();
  const ratio = player.duration > 0 ? Math.min(1, player.position / player.duration) : 0;
  return (
    <motion.div role="region" aria-label={t('player.mini')} aria-hidden={!present || undefined} inert={!present}
      style={{ pointerEvents: present ? undefined : 'none' }} initial={reduced ? false : { opacity: 0, y: 8 }}
      animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: 8 }}>
      <div className={classes.mini}>
        <ActionIcon variant="subtle"
          aria-label={player.playing ? t('player.pause', { name: track.name }) : t('player.play', { name: track.name })}
          onClick={() => player.toggle(track)}>
          <PlaybackIcon playing={player.playing} size={16} />
        </ActionIcon>
        <span className={classes.miniTitle} title={track.name}>{track.name}</span>
        <Anchor component="button" type="button" size="xs" onClick={() => onShow(track.fileId)}>{t('player.show')}</Anchor>
        <ActionIcon variant="subtle" color="gray" aria-label={t('player.close')} onClick={player.stop}>
          <IconX size={14} aria-hidden />
        </ActionIcon>
      </div>
      <div className={classes.progress} aria-hidden>
        <motion.div key={`${track.fileId}/${track.revision}`} className={classes.progressFill}
          initial={false} animate={{ scaleX: ratio }} />
      </div>
    </motion.div>
  );
}
