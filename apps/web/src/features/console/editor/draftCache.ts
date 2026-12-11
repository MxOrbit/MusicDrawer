import type { FileDraft } from './fileDraft';

/** The most files whose unsaved edits the browser tab remembers. The least recently edited one goes first. */
export const MAX_REMEMBERED_DRAFTS = 50;

interface RememberedDraft {
  /** The revision of the file the draft was typed against. A save is only valid for that revision. */
  revision: string;
  draft: FileDraft;
}

const drafts = new Map<string, RememberedDraft>();

export function recallDraft(fileId: string): RememberedDraft | undefined {
  return drafts.get(fileId);
}

/** Remembers the unsaved edits of one file, or forgets the file when nothing is left to save. */
export function rememberDraft(fileId: string, revision: string, draft: FileDraft): void {
  drafts.delete(fileId);
  if (Object.keys(draft).length === 0) {
    return;
  }
  drafts.set(fileId, { revision, draft });
  while (drafts.size > MAX_REMEMBERED_DRAFTS) {
    const oldest = drafts.keys().next().value;
    if (oldest === undefined) break;
    drafts.delete(oldest);
  }
}

export function forgetDraft(fileId: string): void {
  drafts.delete(fileId);
}

/** Forgets every draft. Tests use it to start from a clean tab. */
export function forgetAllDrafts(): void {
  drafts.clear();
}
