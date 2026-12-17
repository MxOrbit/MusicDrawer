import { Modal, type ModalProps } from '@mantine/core';
import { animate } from 'motion/react';
import { useCallback, useLayoutEffect, useRef } from 'react';
import { uiTransition, useReducedUiMotion } from './motion';

export function MotionModal({ opened, ...props }: ModalProps) {
  const reduced = useReducedUiMotion();
  const initiallyOpen = useRef(opened);
  const shown = useRef(false);
  const returnFocus = props.returnFocus !== false;

  useLayoutEffect(() => {
    if (!opened || !returnFocus || !initiallyOpen.current) return;
    const trigger = document.activeElement;
    if (!(trigger instanceof HTMLElement) || trigger === document.body) return;
    // Conditionally mounted modals leave without an opened=false render for Mantine to restore focus from.
    return () => queueMicrotask(() => {
      if (document.activeElement === document.body && trigger.isConnected && !trigger.closest('[inert]')) {
        trigger.focus({ preventScroll: true });
      }
    });
  }, [opened, returnFocus]);

  const attach = useCallback((element: HTMLDivElement | null) => {
    // Mantine transitions subsequent opened changes. An already-open mount starts in its entered state.
    if (element === null || !initiallyOpen.current || shown.current) return;
    shown.current = true;
    if (reduced) return;
    const entrance = animate(element, { opacity: [0.55, 1] }, uiTransition);
    return () => {
      entrance.stop();
      element.style.removeProperty('opacity');
    };
  }, [reduced]);

  return <Modal {...props} ref={attach} opened={opened} inert={!opened || props.inert} aria-hidden={!opened || props['aria-hidden']} />;
}
