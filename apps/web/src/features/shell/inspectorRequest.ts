import type { MissingTag } from '../../api/query';
import type { ConsoleJobKind, FileJobKind, Job, JobKind } from '../../api/types';
import type { SelectionScope } from '../console/editor';
import type { EditorRequest } from '../console/editorContract';
import type { ActionScope } from '../files/ScopeSummary';
import type { ListRow } from '../files/model';

/** What a job started from the inspector works on. */
export type ActionTarget =
  | { kind: 'folder'; directory: string }
  | {
      kind: 'files';
      scope: ActionScope;
      selection?: readonly string[];
      /** A one-off lookup from the library's missing-field filter. */
      fill?: {
        field: MissingTag;
        directory: string;
        scopeKey: string;
        maxRevision: number;
        onChanged: () => void;
        onStarted: (job: Job) => void;
      };
    }
  | { kind: 'retry_items'; jobId: string; files: readonly { id: string; path: string }[] }
  /** The files a finished job could not complete. They stay in the folder of that job. */
  | { kind: 'missing_tags'; job: Job; count: number };

/**
 * What a list asks the inspector to show. `row` carries the list row that was activated, so the
 * inspector can show what the job recorded without loading the list again.
 */
export type InspectorRequest =
  /** `jobId` is set when the row belongs to a job's results, so the panel can ask why the run ended as it did. */
  | { mode: 'file'; fileId: string; rowKey: string; row?: ListRow; jobKind?: JobKind; jobId?: string; focusOnOpen?: boolean; editField?: MissingTag }
  | { mode: 'record'; rowKey: string; jobId: string; row: ListRow; jobKind?: JobKind }
  | { mode: 'editor'; request: Exclude<EditorRequest, { mode: 'single' }>; scope?: SelectionScope; rowKey?: string }
  | { mode: 'action'; kind: ConsoleJobKind; target: Extract<ActionTarget, { kind: 'folder' }>; rowKey?: string }
  | { mode: 'action'; kind: FileJobKind; target: Exclude<ActionTarget, { kind: 'folder' }>; rowKey?: string }
  | { mode: 'job'; jobId: string };

/** Whether the request needs the wide inspector that overlays the list. */
export function isWide(request: InspectorRequest | null): boolean {
  return request?.mode === 'editor' && request.request.mode === 'release';
}
