import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import type { LibraryDeleteScope } from '../../api/library';
import type { Job } from '../../api/types';
import type { InspectorRequest } from './inspectorRequest';

interface ShellState {
  /** What the inspector shows now. */
  request: InspectorRequest | null;
  inspectorInstance: number;
  /** Opens the inspector and restores focus to the initiating control on close. */
  open: (request: InspectorRequest, trigger?: HTMLElement) => void;
  close: () => void;
  closeIfCurrent: (instance: number) => void;
  deletionScope: LibraryDeleteScope | null;
  previewLibraryDeletion: (scope: LibraryDeleteScope, trigger: HTMLElement) => void;
  closeLibraryDeletion: (restoreFocus?: boolean) => void;
  /** A polite announcement for screen readers, such as "Tag job started". */
  announce: (message: string) => void;
  announcement: string;
  /** The job the user started last, shown as a status in the selection pill for a short time. */
  lastStarted: Job | null;
  /** Called when a job was created from anywhere in the shell. */
  jobStarted: (job: Job) => void;
}

const STARTED_NOTICE_MS = 6_000;

const ShellContext = createContext<ShellState | null>(null);

export function ShellProvider({ children, onJobStarted }: { children: ReactNode; onJobStarted: (job: Job) => void }) {
  const [inspector, setInspector] = useState<{ request: InspectorRequest; instance: number } | null>(null);
  // Open and close invalidate pending callbacks immediately, including before React commits the new panel.
  const currentInstance = useRef(0);
  const [lastStarted, setLastStarted] = useState<Job | null>(null);
  const [announcement, setAnnouncement] = useState('');
  const [deletionScope, setDeletionScope] = useState<LibraryDeleteScope | null>(null);
  const deletionTrigger = useRef<HTMLElement | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const selectionAction = useRef<'archive' | 'retry' | null>(null);

  const open = useCallback((next: InspectorRequest, trigger?: HTMLElement) => {
    if (opener.current === null || !opener.current.isConnected || next.mode === 'action') {
      const active = trigger ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null);
      const menuTrigger = active?.closest('[role="menu"]')?.getAttribute('aria-labelledby');
      opener.current = menuTrigger ? document.getElementById(menuTrigger) : active;
      selectionAction.current = next.mode !== 'action' ? null
        : next.target.kind === 'retry_items' ? 'retry'
        : next.kind === 'archive_music' && next.target.kind === 'files' ? 'archive' : null;
    }
    currentInstance.current += 1;
    setInspector({ request: next, instance: currentInstance.current });
  }, []);

  const close = useCallback(() => {
    currentInstance.current += 1;
    const closedInstance = currentInstance.current;
    setInspector(null);
    const target = opener.current;
    const action = selectionAction.current;
    opener.current = null;
    selectionAction.current = null;
    window.requestAnimationFrame(() => {
      if (currentInstance.current !== closedInstance) return;
      const fallback = action && !target?.isConnected
        ? document.querySelector<HTMLElement>(`[data-selection-action="${action}"], [data-selection-action="more"]`)
        : null;
      const candidate = fallback ?? target;
      const menu = candidate?.closest('#shell-sidebar[inert]') ? document.getElementById('shell-menu') : null;
      const visible = candidate?.isConnected && !candidate.closest('[inert]') ? candidate : null;
      (menu ?? visible ?? (target ? document.getElementById('main') : null))?.focus({ preventScroll: true });
    });
  }, []);

  const closeIfCurrent = useCallback((instance: number) => {
    if (currentInstance.current === instance) close();
  }, [close]);

  const previewLibraryDeletion = useCallback((scope: LibraryDeleteScope, trigger: HTMLElement) => {
    deletionTrigger.current = trigger;
    setDeletionScope(scope);
  }, []);

  const closeLibraryDeletion = useCallback((restoreFocus = true) => {
    setDeletionScope(null);
    const trigger = deletionTrigger.current;
    deletionTrigger.current = null;
    if (restoreFocus && trigger) {
      window.requestAnimationFrame(() => {
        const focus = trigger.isConnected ? trigger : document.querySelector<HTMLElement>('[data-selection-action="delete"]')
          ?? document.querySelector<HTMLElement>('[data-selection-action="more"]')
          ?? document.getElementById('main');
        focus?.focus({ preventScroll: true });
      });
    }
  }, []);

  useEffect(() => {
    if (lastStarted === null) return;
    const timer = window.setTimeout(() => setLastStarted(null), STARTED_NOTICE_MS);
    return () => window.clearTimeout(timer);
  }, [lastStarted]);

  const announce = useCallback((message: string) => setAnnouncement(message), []);
  const jobStarted = useCallback((job: Job) => {
    setLastStarted(job);
    onJobStarted(job);
  }, [onJobStarted]);

  const value = useMemo(
    () => ({ request: inspector?.request ?? null, inspectorInstance: inspector?.instance ?? 0, open, close, closeIfCurrent,
      deletionScope, previewLibraryDeletion, closeLibraryDeletion, announce, announcement, lastStarted, jobStarted }),
    [inspector, open, close, closeIfCurrent, deletionScope, previewLibraryDeletion, closeLibraryDeletion, announce, announcement, lastStarted, jobStarted],
  );
  return <ShellContext.Provider value={value}>{children}</ShellContext.Provider>;
}

export function useShell(): ShellState {
  const value = useContext(ShellContext);
  if (value === null) {
    throw new Error('useShell must be used inside ShellProvider');
  }
  return value;
}
