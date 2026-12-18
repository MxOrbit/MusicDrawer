import type { QueueNode } from './types';
import type { components } from './schema';

type Schemas = components['schemas'];
export type CleanupCategory = Schemas['CleanupCategory'];
export type CleanupOptions = Schemas['CleanupOptions'];
export type CleanupStatus = Schemas['CleanupStatus'];
export type CleanupCandidate = Schemas['CleanupCandidate'];
export type CleanupEntry = Schemas['CleanupEntry'];
export type CleanupPreview = Schemas['CleanupPreview'];
export type CleanupSummary = Schemas['CleanupPage']['summary'];
export type CleanupResult = Schemas['CleanupResult'];
export type CleanupReason = Schemas['CleanupReason'];
export type CleanupRequest = Schemas['CleanupRequest'];
export type CleanupOperation = Schemas['CleanupOperation'];

export function isCleanupOperationActive(operation: CleanupOperation): boolean {
  return operation.status === 'queued' || operation.status === 'running';
}

export interface CleanupFilters {
  search?: string;
  category?: CleanupCategory;
  status?: CleanupStatus;
  reason?: CleanupReason;
}

export function isCleanupReviewRequired(node: QueueNode): boolean {
  return node.cleanup_operation && node.state === 'finished' && node.reminders.needs_review > 0;
}
