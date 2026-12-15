import type { CleanupCategory, CleanupEntry, CleanupStatus } from '../../api/cleanup';
import { CLEANUP_CATEGORIES, CLEANUP_STATUSES } from './options';

export interface CleanupMemberSelection {
  candidate: string;
  id: string;
  path: string;
  kind: CleanupEntry['kind'];
}

export function containsMember(parent: Pick<CleanupMemberSelection, 'path' | 'kind'>, path: string): boolean {
  return parent.kind === 'directory' && path.startsWith(parent.path + '/');
}

export interface CleanupView {
  category: CleanupCategory | null;
  status: CleanupStatus | null;
  page: number;
  expanded: { id: string; page: number } | null;
  members: readonly CleanupMemberSelection[];
}

export const EMPTY_CLEANUP_VIEW: CleanupView = {
  category: null,
  status: null,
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
    page: pageNumber(saved.page),
    expanded: typeof saved.expanded?.id === 'string' ? { id: saved.expanded.id, page: pageNumber(saved.expanded.page) } : null,
    members: Array.isArray(saved.members) ? saved.members.filter((member) =>
      typeof member?.id === 'string' && typeof member?.candidate === 'string' && typeof member?.path === 'string'
      && (member.kind === 'file' || member.kind === 'directory' || member.kind === 'symlink' || member.kind === 'other'),
    ) : [],
  };
}
