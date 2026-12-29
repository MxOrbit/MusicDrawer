import type { MissingTag } from '../../api/query';
import type { Job } from '../../api/types';

/**
 * What the shell asks the editor to open. The editor lives in `features/console/editor` and exports
 * `EditorInspector`. IDs are file IDs from the current inventory, in the order the user sees them.
 * The editor reads files with `GET /api/refinement/files?file_id`, previews with
 * `POST /api/refinement/preview` and submits `POST /api/refinement/jobs {confirmation_id}`.
 */
export type EditorRequest =
  | { mode: 'single'; fileId: string; editField?: MissingTag }
  | { mode: 'bulk'; fileIds: readonly string[] }
  | { mode: 'release'; fileIds: readonly string[] };

export interface EditorInspectorProps {
  request: EditorRequest;
  /** The user left the editor without submitting. The shell restores focus and the list. */
  onClose: () => void;
  /** The server accepted the edit. The shell announces the job and keeps the selection. */
  onSubmitted: (job: Job) => void;
}
