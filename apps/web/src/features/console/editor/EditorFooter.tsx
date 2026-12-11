import type { ReactNode } from 'react';
import { createPortal } from 'react-dom';
import layout from './Layout.module.css';

interface EditorFooterProps {
  /** Undefined keeps the actions in a sticky footer here. An element receives them. Null waits for the element. */
  host: HTMLElement | null | undefined;
  children: ReactNode;
}

/** The submit actions of an editor. The shell may host them in its own sticky inspector footer. */
export function EditorFooter({ host, children }: EditorFooterProps) {
  const content = <div className={layout.footerContent}>{children}</div>;
  if (host === undefined) {
    return <div className={layout.footer}>{content}</div>;
  }
  return host === null ? null : createPortal(content, host);
}
