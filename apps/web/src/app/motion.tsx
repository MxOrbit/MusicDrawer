import { useReducedMotion } from '@mantine/hooks';
import { MotionConfig, type Transition } from 'motion/react';
import { createContext, useContext, type ReactNode } from 'react';

export const motionDuration = 150;
export const motionEase = [0.2, 0, 0, 1] as const;
export const uiTransition = { type: 'tween', duration: motionDuration / 1000, ease: motionEase } satisfies Transition;
const instant = { duration: 0 } satisfies Transition;
const ReducedMotionContext = createContext(false);

export function MotionProvider({ children }: { children: ReactNode }) {
  const reduced = useReducedMotion(undefined, { getInitialValueInEffect: false });
  return (
    <ReducedMotionContext.Provider value={reduced}>
      <MotionConfig reducedMotion={reduced ? 'always' : 'never'} transition={reduced ? instant : uiTransition}>
        {children}
      </MotionConfig>
    </ReducedMotionContext.Provider>
  );
}

export function useReducedUiMotion() {
  return useContext(ReducedMotionContext);
}
