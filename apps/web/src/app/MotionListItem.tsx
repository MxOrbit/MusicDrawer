import { motion, useIsPresent } from 'motion/react';
import type { ComponentProps } from 'react';
import { useReducedUiMotion } from './motion';

export function MotionListItem({ inert, ...props }: ComponentProps<typeof motion.li>) {
  const present = useIsPresent();
  const reduced = useReducedUiMotion();
  return (
    <motion.li
      {...props}
      inert={inert || !present}
      aria-hidden={!present || props['aria-hidden']}
      layout={reduced ? false : 'position'}
      initial={reduced ? false : { opacity: 0 }}
      animate={{ opacity: 1 }}
      exit={{ opacity: reduced ? 1 : 0 }}
    />
  );
}
