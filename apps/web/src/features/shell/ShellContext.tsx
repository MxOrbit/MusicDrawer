import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import type { LibraryDeleteScope } from '../../api/library';
import type { Job } from '../../api/types';
import type { InspectorRequest } from './inspectorRequest';

interface ShellState {
  /** What the inspector shows now. */
  request: InspectorRequest | null;
  actionInstance: number;
  /** Opens the inspector. The element that has focus now gets it back when it closes. */
  open: (request: InspectorRequest) => void;
  close: () => void;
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
  const [request, setRequest] = useState<InspectorRequest | null>(null);
  const [actionInstance, setActionInstance] = useState(0);
  const [lastStarted, setLastStarted] = useState<Job | null>(null);
  const [announcement, setAnnouncement] = useState('');
  const [deletionScope, setDeletionScope] = useState<LibraryDeleteScope | null>(null);
  const deletionTrigger = useRef<HTMLElement | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const selectionArchive = useRef(false);

  const open = useCallback((next: InspectorRequest) => {
    if (opener.current === null || !opener.current.isConnected || next.mode === 'action') {
      const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      const trigger = active?.closest('[role="menu"]')?.getAttribute('aria-labelledby');
      opener.current = trigger ? document.getElementById(trigger) : active;
      selectionArchive.current = next.mode === 'action' && next.kind === 'archive_music' && next.target.kind === 'files';
    }
    if (next.mode === 'action') setActionInstance((instance) => instance + 1);
    setRequest(next);
  }, []);

  const close = useCallback(() => {
    setRequest(null);
    const target = opener.current;
    const fromSelection = selectionArchive.current;
    opener.current = null;
    selectionArchive.current = false;
    window.requestAnimationFrame(() => {
      const fallback = fromSelection && !target?.isConnected
        ? document.querySelector<HTMLElement>('[data-selection-action="archive"], [data-selection-action="more"]')
        : null;
      (fallback ?? target)?.focus({ preventScroll: true });
    });
  }, []);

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
    () => ({ request, actionInstance, open, close, deletionScope, previewLibraryDeletion, closeLibraryDeletion, announce, announcement, lastStarted, jobStarted }),
    [request, actionInstance, open, close, deletionScope, previewLibraryDeletion, closeLibraryDeletion, announce, announcement, lastStarted, jobStarted],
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
