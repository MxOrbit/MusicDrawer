import { AnimatePresence, motion, useAnimationControls, usePresence } from 'motion/react';
import { useEffect, useLayoutEffect, useRef, type ReactNode } from 'react';
import { uiTransition, useReducedUiMotion } from './motion';

const closed = { height: 0, opacity: 0, overflow: 'clip' };
const opened = { height: 'auto', opacity: 1, overflow: 'visible' };

interface DisclosureProps {
  id?: string;
  className?: string;
  children: ReactNode;
}

function DisclosureContent({ id, className, children }: DisclosureProps) {
  const [present, safeToRemove] = usePresence();
  const controls = useAnimationControls();
  const reduced = useReducedUiMotion();
  const container = useRef<HTMLDivElement>(null);
  const height = useRef(0);

  useLayoutEffect(() => {
    const element = container.current;
    if (element === null || !present) return;
    const measure = () => { height.current = element.offsetHeight; };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, [present]);

  useEffect(() => {
    if (reduced) {
      if (present) controls.set(opened);
      else safeToRemove?.();
      return;
    }
    let current = true;
    const target = present
      ? { height: opened.height, opacity: opened.opacity, transitionEnd: { overflow: opened.overflow } }
      : closed;
    void controls.start(target, uiTransition).then(() => {
      if (current && !present) safeToRemove?.();
    });
    return () => {
      current = false;
      controls.stop();
    };
  }, [controls, present, reduced, safeToRemove]);

  return (
    <motion.div
      ref={container}
      id={id}
      className={className}
      inert={!present}
      aria-hidden={!present || undefined}
      initial={reduced ? false : closed}
      animate={controls}
    >
      {present ? children : <div style={{ height: height.current }} />}
    </motion.div>
  );
}

export function MotionDisclosure({ open, id, className, children }: DisclosureProps & { open: boolean }) {
  return (
    <AnimatePresence initial={false}>
      {open ? <DisclosureContent key="content" id={id} className={className}>{children}</DisclosureContent> : null}
    </AnimatePresence>
  );
}
