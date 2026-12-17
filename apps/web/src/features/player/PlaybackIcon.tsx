import { IconPlayerPause, IconPlayerPlay } from '@tabler/icons-react';
import { motion } from 'motion/react';
import { useReducedUiMotion } from '../../app/motion';
import classes from './Player.module.css';

export function PlaybackIcon({ playing, size }: { playing: boolean; size: number }) {
  const reduced = useReducedUiMotion();
  const Icon = playing ? IconPlayerPause : IconPlayerPlay;
  return (
    <motion.span key={String(playing)} className={classes.playbackIcon} aria-hidden
      initial={reduced ? false : { opacity: 0.55 }} animate={{ opacity: 1 }}>
      <Icon size={size} />
    </motion.span>
  );
}
