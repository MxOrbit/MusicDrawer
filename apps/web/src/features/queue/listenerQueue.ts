import { isJobActive, isJobInProgress, isMainQueueNode, type Job, type JobRun, type ListenerBatch, type ListenerView, type QueueNode } from '../../api/types';
import type { QueueGraph } from './graph';

export type ListenerReminder = 'batch' | 'incident';
export type ListenerDismissals = Readonly<Record<string, string>>;

export interface ListenerQueueItem {
  sourceId: string;
  directory: string;
  batch: ListenerBatch | null;
  incident: ListenerView['incident'];
  node: QueueNode | undefined;
  active: boolean;
  backlog: number;
  cleanup: QueueNode[];
}

export type QueueEntry = { kind: 'job'; node: QueueNode } | { kind: 'listener'; listener: ListenerQueueItem };

export function listenerDismissalKey(directory: string, reminder: ListenerReminder): string {
  return `${reminder}:${directory}`;
}

export function isListenerJob(job: Job): boolean {
  return job.origin?.trigger === 'scan_added' || job.origin?.trigger === 'filesystem';
}

export function isListenerFailure({ result }: Pick<JobRun, 'result'>): boolean {
  return result === 'failed' || result === 'partially_failed';
}

export function hasListenerReminder(run: Pick<JobRun, 'result' | 'reminders'>): boolean {
  return isListenerFailure(run) || run.reminders.needs_review > 0 || run.reminders.related_incomplete > 0;
}

function mergeDirectoryViews(left: ListenerView, right: ListenerView): ListenerView {
  // A deleted source can still have retained or queued batches after the same directory is configured again.
  const preferred = right.incident || right.enabled ? right : left;
  const latest = (right.latest?.job.created_at ?? -Infinity) >= (left.latest?.job.created_at ?? -Infinity) ? right : left;
  let current = left.current ?? right.current;
  if (left.current && right.current) {
    const a = left.current.job;
    const b = right.current.job;
    const aStarted = isJobInProgress(a);
    const bStarted = isJobInProgress(b);
    if (aStarted === bStarted ? b.created_at < a.created_at : bStarted) current = right.current;
  }
  return {
    ...preferred,
    current,
    latest: latest.latest,
    visible_until: latest.visible_until,
    backlog: left.backlog + right.backlog + Number(Boolean(left.current && right.current)),
  };
}

export function projectQueue(graph: QueueGraph, views: readonly ListenerView[], dismissed: ListenerDismissals, now: number) {
  const byDirectory = new Map<string, ListenerView>();
  const directories = new Map<string, string>();
  for (const view of views) {
    directories.set(view.source_id, view.directory);
    const previous = byDirectory.get(view.directory);
    byDirectory.set(view.directory, previous ? mergeDirectoryViews(previous, view) : view);
  }

  const listeners = new Map<QueueNode | string, ListenerQueueItem>();
  const cleanups = new Map<string, QueueNode[]>();
  for (const node of graph.nodes) {
    if (!node.cleanup_operation || node.listener_source_id == null) continue;
    const directory = directories.get(node.listener_source_id);
    if (directory === undefined) continue;
    const operations = cleanups.get(directory) ?? [];
    operations.push(node);
    cleanups.set(directory, operations);
  }
  let expiresAt: number | null = null;
  let activeCount = 0;

  for (const view of byDirectory.values()) {
    const { source_id: sourceId, directory, latest, visible_until: deadline } = view;
    const incident = view.incident?.id === dismissed?.[listenerDismissalKey(directory, 'incident')] ? null : view.incident;
    const current = view.current && isJobActive(view.current.job) ? view.current : null;
    const cleanup = cleanups.get(directory) ?? [];
    const active = current !== null || cleanup.length > 0;
    if (active) activeCount++;
    let batch = current;
    if (!current && latest && !isJobActive(latest.job)) {
      if (hasListenerReminder(latest.job)) {
        if (latest.job.id !== dismissed?.[listenerDismissalKey(directory, 'batch')]) batch = latest;
      } else if (!active && deadline !== null && now < deadline) {
        batch = latest;
        expiresAt = expiresAt === null ? deadline : Math.min(expiresAt, deadline);
      }
    }
    if (!batch && !incident && !active) continue;
    const node = current ? graph.byJob.get(current.job.id)?.find(isMainQueueNode) : undefined;
    listeners.set(node ?? cleanup[0] ?? directory, { sourceId, directory, batch, incident, node, active, backlog: view.backlog, cleanup });
  }

  const entries: QueueEntry[] = [];
  // Preserve admission order for rows with queue nodes. The graph itself also retains every backlog batch.
  for (const node of graph.nodes) {
    const listener = listeners.get(node);
    if (listener) {
      entries.push({ kind: 'listener', listener });
      listeners.delete(node);
      continue;
    }
    if (node.listener_source_id == null) {
      activeCount++;
      entries.push({ kind: 'job', node });
    }
  }
  for (const listener of listeners.values()) {
    if (listener.active) entries.push({ kind: 'listener', listener });
  }
  for (const listener of listeners.values()) {
    if (!listener.active) entries.push({ kind: 'listener', listener });
  }

  return { entries, expiresAt, activeCount };
}
