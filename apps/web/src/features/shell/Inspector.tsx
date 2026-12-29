import { ActionIcon } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { IconX } from '@tabler/icons-react';
import { animate, AnimatePresence, motion, useMotionValue, usePresence, useTransform } from 'motion/react';
import { useEffect, useLayoutEffect, useRef, useState, type RefObject } from 'react';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import { uiTransition, useReducedUiMotion } from '../../app/motion';
import type { EditorRequest } from '../console/editorContract';
import { EditorInspector, type SelectionScope } from '../console/editor';
import { useJob } from '../jobs/queries';
import { jobScopeLabel, selectedTagFieldLabel } from '../jobs/labels';
import { ActionPanel } from './ActionPanel';
import { FilePanel, filePanelTitle, RecordPanel } from './FilePanel';
import { isWide, type InspectorRequest } from './inspectorRequest';
import { JobPanel } from './JobPanel';
import { useShell } from './ShellContext';
import classes from './Inspector.module.css';

interface Heading {
  title: string;
  subtitle?: string;
}

function useHeading(request: InspectorRequest): Heading {
  const { t } = useTranslation();
  const job = useJob(request.mode === 'job' ? request.jobId : request.mode === 'record' ? request.jobId : '');
  switch (request.mode) {
    case 'file':
      return { title: filePanelTitle(request.row, t('inspector.file')), subtitle: request.row?.result ? t('inspector.fileInRun') : undefined };
    case 'record':
      return { title: filePanelTitle(request.row, t('inspector.file')), subtitle: t('inspector.recordOf') };
    case 'job':
      return { title: t('inspector.jobDetails'), subtitle: job.data ? `${t(`jobKind.${job.data.kind}`)} · ${jobScopeLabel(t, job.data)}` : undefined };
    case 'editor':
      return {
        title: request.request.mode === 'release' ? t('selection.matchRelease') : t('selection.editTagsMany'),
        subtitle: t('actions.scope', { count: request.request.fileIds.length }),
      };
    case 'action': {
      const target = request.target;
      if (request.kind === 'archive_music') return { title: t('musicArchive.title') };
      if (request.kind === 'tag' && target.kind === 'files' && target.fill) {
        return { title: t('tagging.fillOnly', { field: selectedTagFieldLabel(t, target.fill.field) }) };
      }
      return {
        title: t(`actionTitle.${request.kind}`),
        subtitle: target.kind === 'missing_tags' ? t('inspector.targetMissing', { count: target.count }) : undefined,
      };
    }
  }
}

/** The right-hand panel. It shows details and forms next to the list, so the list never goes away. */
export function Inspector({ overlay }: { overlay: boolean }) {
  const { request } = useShell();
  return (
    <AnimatePresence>
      {request === null ? null : <InspectorFrame key="inspector" request={request} overlay={overlay} />}
    </AnimatePresence>
  );
}

function InspectorFrame({ request, overlay }: { request: InspectorRequest; overlay: boolean }) {
  const { t } = useTranslation();
  const { close } = useShell();
  const heading = useRef<Heading | null>(null);
  const [present, safeToRemove] = usePresence();
  const reduced = useReducedUiMotion();
  const sheet = useMediaQuery('(max-width: 47.99em)', undefined, { getInitialValueInEffect: false });
  const wide = isWide(request);
  const closeImmediately = !present && (reduced || (!overlay && !wide));
  const position = useMotionValue(reduced ? 1 : 0);
  const offset = useTransform(position, (open) => (1 - open) * 16);

  useLayoutEffect(() => {
    if (reduced || closeImmediately) {
      position.jump(present ? 1 : 0);
      return;
    }
    const motion = animate(position, present ? 1 : 0, { ...uiTransition, onComplete: safeToRemove ?? undefined });
    return () => motion.stop();
  }, [closeImmediately, position, present, reduced, safeToRemove]);

  useEffect(() => {
    if (closeImmediately) safeToRemove?.();
  }, [closeImmediately, safeToRemove]);

  if (!present && reduced) return null;

  return (
    <>
      {overlay ? <motion.div className={classes.scrim} onClick={present ? close : undefined} aria-hidden
        style={{ opacity: position, pointerEvents: present ? undefined : 'none' }} /> : null}
      <motion.aside className={classes.inspector} data-wide={wide || undefined} aria-label={t('inspector.label')}
        inert={!present} aria-hidden={!present || undefined}
        style={{ opacity: position, x: sheet ? 0 : offset, y: sheet ? offset : 0, pointerEvents: present ? undefined : 'none' }}>
        {present ? <InspectorContent request={request} overlay={overlay} snapshot={heading} /> : (
          <div className={classes.header} aria-hidden>
            <div>
              <h2 className={classes.title}>{heading.current?.title}</h2>
              {heading.current?.subtitle ? <div className={classes.subtitle}>{heading.current.subtitle}</div> : null}
            </div>
          </div>
        )}
      </motion.aside>
    </>
  );
}

function InspectorContent({ request, overlay, snapshot }: { request: InspectorRequest; overlay: boolean; snapshot: RefObject<Heading | null> }) {
  const { t } = useTranslation();
  const { open, close, closeIfCurrent, announce, jobStarted, inspectorInstance } = useShell();
  const { title, subtitle } = useHeading(request);
  const [footer, setFooter] = useState<HTMLElement | null>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const focusForm = request.mode === 'action'
    && (request.kind === 'archive_music' || request.kind === 'cleanup_scan' || request.target.kind === 'retry_items'
      || (request.target.kind === 'files' && request.target.fill));
  const focusFile = request.mode === 'file' && request.focusOnOpen ? request.fileId : null;
  const editingField = request.mode === 'file' && !!request.editField;

  useLayoutEffect(() => { snapshot.current = { title, subtitle }; }, [snapshot, title, subtitle]);

  useEffect(() => {
    if (!overlay && !focusForm && !focusFile) return;
    const frame = requestAnimationFrame(() => {
      if (editingField && heading.current?.closest('aside')?.contains(document.activeElement)) return;
      heading.current?.focus({ preventScroll: true });
    });
    return () => cancelAnimationFrame(frame);
  }, [overlay, focusForm, focusFile, editingField, inspectorInstance]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented) return;
      // Mantine can remove a dialog during window capture. The event keeps its original path.
      const fromOverlay = event.composedPath().some((node) => node instanceof Element && node.matches('[data-modal-content], [role="menu"], .mantine-Popover-dropdown'));
      const overlayOpen = document.querySelector('[data-modal-content]:not([inert] *), [aria-haspopup][aria-expanded="true"]:not([inert] *)');
      if (!fromOverlay && overlayOpen === null) close();
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [close]);

  const started = (job: Job) => {
    announce(t('inspector.started', { kind: t(`jobKind.${job.kind}`) }));
    closeIfCurrent(inspectorInstance);
    jobStarted(job);
  };

  const editor = (editorRequest: EditorRequest, scope?: SelectionScope) => (
    <EditorInspector key={inspectorInstance} request={editorRequest} scope={scope} footerHost={footer} onClose={close} onSubmitted={started} />
  );

  return (
    <>
      <div className={classes.header}>
        <div style={{ minWidth: 0 }}>
          <h2 ref={heading} className={classes.title} tabIndex={-1}>{title}</h2>
          {subtitle ? <div className={classes.subtitle}>{subtitle}</div> : null}
        </div>
        <ActionIcon variant="subtle" color="gray" aria-label={t('inspector.closeLabel')} onClick={close}>
          <IconX size={18} aria-hidden />
        </ActionIcon>
      </div>
      {request.mode === 'file' ? (
        <FilePanel
          key={request.fileId}
          fileId={request.fileId}
          row={request.row}
          jobId={request.jobId}
          jobKind={request.jobKind ?? null}
          editor={editor({ mode: 'single', fileId: request.fileId, editField: request.editField })}
        />
      ) : null}
      {request.mode === 'record' ? <RecordPanel jobId={request.jobId} row={request.row} jobKind={request.jobKind ?? null} onClose={close} /> : null}
      {request.mode === 'job' ? <JobPanel jobId={request.jobId} onClose={close} /> : null}
      {request.mode === 'action' ? (
        <ActionPanel key={inspectorInstance} action={request.kind} target={request.target} onCancel={close} onCreated={started}
          onCompareFolder={(directory) => open({ mode: 'action', kind: 'find_duplicates', target: { kind: 'folder', directory } })} />
      ) : null}
      {request.mode === 'editor' ? <div className={classes.content}><div className={classes.body}>{editor(request.request, request.scope)}</div></div> : null}
      <div className={classes.footer} ref={setFooter} data-slot />
    </>
  );
}
