import type { CleanupCategory, CleanupEntry, CleanupReason, CleanupStatus } from '../../api/cleanup';
import { CLEANUP_CATEGORIES, CLEANUP_REASONS, CLEANUP_STATUSES } from './options';

export interface CleanupMemberSelection {
  candidate: string;
  id: string;
  path: string;
  kind: CleanupEntry['kind'];
  preview?: CleanupEntry['preview'];
}

export function containsMember(parent: Pick<CleanupMemberSelection, 'path' | 'kind'>, path: string): boolean {
  return parent.kind === 'directory' && path.startsWith(parent.path + '/');
}

export interface CleanupView {
  category: CleanupCategory | null;
  status: CleanupStatus | null;
  reason: CleanupReason | null;
  page: number;
  expanded: { id: string; page: number } | null;
  members: readonly CleanupMemberSelection[];
}

export const EMPTY_CLEANUP_VIEW: CleanupView = {
  category: null,
  status: null,
  reason: null,
  page: 1,
  expanded: null,
  members: [],
};

function pageNumber(value: unknown): number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0 ? value : 1;
}

export function parseCleanupView(value: unknown): CleanupView | undefined {
  if (typeof value !== 'object' || value === null) return undefined;
  const saved = value as Partial<CleanupView>;
  return {
    category: CLEANUP_CATEGORIES.find((category) => category === saved.category) ?? null,
    status: CLEANUP_STATUSES.find((status) => status === saved.status) ?? null,
    reason: CLEANUP_REASONS.find((reason) => reason === saved.reason) ?? null,
    page: pageNumber(saved.page),
    expanded: typeof saved.expanded?.id === 'string' ? { id: saved.expanded.id, page: pageNumber(saved.expanded.page) } : null,
    members: Array.isArray(saved.members) ? saved.members.filter((member) =>
      typeof member?.id === 'string' && typeof member?.candidate === 'string' && typeof member?.path === 'string'
      && (member.kind === 'file' || member.kind === 'directory' || member.kind === 'symlink' || member.kind === 'other'),
    ) : [],
  };
}
