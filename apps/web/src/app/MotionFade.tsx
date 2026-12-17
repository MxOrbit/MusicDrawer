import { motion, type HTMLMotionProps } from 'motion/react';
import { useReducedUiMotion } from './motion';

export function MotionFade(props: HTMLMotionProps<'div'>) {
  const reduced = useReducedUiMotion();
  return <motion.div {...props} initial={reduced ? false : { opacity: 0.55 }} animate={{ opacity: 1 }} />;
}
