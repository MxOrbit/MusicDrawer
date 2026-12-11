import { ActionIcon } from '@mantine/core';
import { IconX } from '@tabler/icons-react';
import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';
import type { EditorRequest } from '../console/editorContract';
import { EditorInspector, type SelectionScope } from '../console/editor';
import { useJob } from '../jobs/queries';
import { ScanFilePanel } from '../scanFile/ScanFilePanel';
import { ActionPanel } from './ActionPanel';
import { FilePanel, filePanelTitle, RecordPanel } from './FilePanel';
import { isWide, type InspectorRequest } from './inspectorRequest';
import { JobPanel } from './JobPanel';
import { useShell } from './ShellContext';
import { useFolderLabel } from './labels';
import classes from './Inspector.module.css';

function useHeading(request: InspectorRequest): { title: string; subtitle?: string } {
  const { t } = useTranslation();
  const folder = useFolderLabel();
  const job = useJob(request.mode === 'job' ? request.jobId : request.mode === 'record' ? request.jobId : '');
  switch (request.mode) {
    case 'file':
      return { title: filePanelTitle(request.row, t('inspector.file')), subtitle: request.row?.result ? t('inspector.fileInRun') : undefined };
    case 'record':
      return { title: filePanelTitle(request.row, t('inspector.file')), subtitle: t('inspector.recordOf') };
    case 'job':
      return { title: t('inspector.jobDetails'), subtitle: job.data ? `${t(`jobKind.${job.data.kind}`)} · ${folder(job.data.directory)}` : undefined };
    case 'scan_file':
      return { title: t('scanFile.title'), subtitle: t('scanFile.subtitle') };
    case 'editor':
      return {
        title: request.request.mode === 'release' ? t('selection.matchRelease') : t('selection.editTagsMany'),
        subtitle: t('actions.scope', { count: request.request.fileIds.length }),
      };
    case 'action': {
      const target = request.target;
      return {
        title: t(`actionTitle.${request.kind}`),
        subtitle: target.kind === 'folder' ? t('inspector.targetFolder', { folder: folder(target.directory) })
          : target.kind === 'files' ? t('actions.scope', { count: target.scope.ids.length })
          : t('inspector.targetMissing', { count: target.count }),
      };
    }
  }
}

/** The right-hand panel. It shows details and forms next to the list, so the list never goes away. */
export function Inspector() {
  const { request } = useShell();
  return request === null ? null : <InspectorFrame request={request} />;
}

function InspectorFrame({ request }: { request: InspectorRequest }) {
  const { t } = useTranslation();
  const { close, announce, jobStarted } = useShell();
  const { title, subtitle } = useHeading(request);
  const [footer, setFooter] = useState<HTMLElement | null>(null);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const overlayOpen = document.querySelector('[data-mantine-modal], .mantine-Popover-dropdown, .mantine-Menu-dropdown');
      if (event.key === 'Escape' && !event.defaultPrevented && overlayOpen === null) {
        close();
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [close]);

  const started = (job: Job) => {
    announce(t('inspector.started', { kind: t(`jobKind.${job.kind}`) }));
    close();
    jobStarted(job);
  };

  const editor = (editorRequest: EditorRequest, scope?: SelectionScope) => (
    <EditorInspector request={editorRequest} scope={scope} footerHost={footer} onClose={close} onSubmitted={started} />
  );

  return (
    <>
      <div className={classes.scrim} onClick={close} aria-hidden />
      <aside className={classes.inspector} data-wide={isWide(request) || undefined} aria-label={t('inspector.label')}>
        <div className={classes.header}>
          <div style={{ minWidth: 0 }}>
            <h2 className={classes.title} tabIndex={-1}>{title}</h2>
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
            editor={editor({ mode: 'single', fileId: request.fileId })}
          />
        ) : null}
        {request.mode === 'record' ? <RecordPanel jobId={request.jobId} row={request.row} jobKind={request.jobKind ?? null} onClose={close} /> : null}
        {request.mode === 'scan_file' ? <ScanFilePanel key={request.directory} directory={request.directory} onClose={close} /> : null}
        {request.mode === 'job' ? <JobPanel jobId={request.jobId} onClose={close} /> : null}
        {request.mode === 'action' ? (
          <ActionPanel key={request.kind} action={request.kind} target={request.target} onCancel={close} onCreated={started} />
        ) : null}
        {request.mode === 'editor' ? <div className={classes.content}><div className={classes.body}>{editor(request.request, request.scope)}</div></div> : null}
        <div className={classes.footer} ref={setFooter} data-slot />
      </aside>
    </>
  );
}
