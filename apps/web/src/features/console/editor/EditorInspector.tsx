import type { EditorInspectorProps, EditorRequest } from '../editorContract';
import { BulkEditPanel } from './BulkEditPanel';
import { FileTagsEditor } from './FileTagsEditor';
import { ReleaseMatchPanel } from './ReleaseMatchPanel';
import type { EditorCallbacks, SelectionScope } from './types';

/** What the shell may add to the contract's props. All of it is optional. */
export interface EditorInspectorExtras extends Pick<EditorCallbacks, 'onViewJob' | 'onDirtyChange' | 'footerHost'> {
  /** The hidden and unavailable counts of the selection, from its review. Without them the editor counts unavailable files itself. */
  scope?: SelectionScope;
}

/** Release matching needs the wide inspector. The other modes fit the normal column. */
export function editorNeedsWideInspector(request: EditorRequest): boolean {
  return request.mode === 'release';
}

/**
 * The body of the inspector for tag editing. It has no frame, title or close button, because the shell
 * provides them. Submit actions render in a sticky footer, either here or in the shell's footer element.
 */
export function EditorInspector({ request, onSubmitted, scope, onViewJob, onDirtyChange, footerHost }: EditorInspectorProps & EditorInspectorExtras) {
  const callbacks: EditorCallbacks = { onJobCreated: onSubmitted, onViewJob, onDirtyChange, footerHost };
  switch (request.mode) {
    case 'single':
      return <FileTagsEditor key={request.fileId} fileId={request.fileId} editField={request.editField} {...callbacks} />;
    case 'bulk':
      return <BulkEditPanel key={request.fileIds.join('\n')} fileIds={request.fileIds} scope={scope} {...callbacks} />;
    case 'release':
      return <ReleaseMatchPanel key={request.fileIds.join('\n')} fileIds={request.fileIds} scope={scope} {...callbacks} />;
  }
}
