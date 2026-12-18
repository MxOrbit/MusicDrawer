import { isCleanupReviewRequired } from '../../api/cleanup';
import { isJobActive, type QueueBlocker, type QueueNode } from '../../api/types';

export interface QueueEdge {
  node: QueueNode;
  scopes: QueueBlocker[];
}

export interface QueueGraph {
  nodes: QueueNode[];
  byJob: ReadonlyMap<string, QueueNode[]>;
  blockers: ReadonlyMap<string, QueueEdge[]>;
  upstreamWait: ReadonlyMap<string, QueueNode>;
}

export interface BlockerRow {
  from: QueueNode;
  edge: QueueEdge;
  depth: number;
  reference: boolean;
}

/** Index in server order. Edges only point to earlier nodes in this snapshot. */
export function indexQueue(snapshot: QueueNode[]): QueueGraph {
  const nodes = snapshot.filter(isJobActive);
  const earlier = new Map<string, QueueNode>();
  const byJob = new Map<string, QueueNode[]>();
  const blockers = new Map<string, QueueEdge[]>();
  const upstreamWait = new Map<string, QueueNode>();
  for (const node of snapshot) {
    // A finished cleanup can still own a filesystem checkpoint.
    if (!isJobActive(node) && !isCleanupReviewRequired(node)) continue;
    const direct = new Map<string, QueueEdge>();
    for (const scope of node.blockers) {
      const parent = earlier.get(scope.id);
      if (!parent) continue;
      let edge = direct.get(parent.id);
      if (!edge) {
        edge = { node: parent, scopes: [] };
        direct.set(parent.id, edge);
      }
      edge.scopes.push(scope);
    }
    const edges = [...direct.values()];
    blockers.set(node.id, edges);
    for (const { node: parent } of edges) {
      const wait = reportsWait(parent) ? parent : upstreamWait.get(parent.id);
      if (wait === undefined) continue;
      upstreamWait.set(node.id, wait);
      break;
    }
    earlier.set(node.id, node);
    const related = byJob.get(node.job_id);
    if (related) related.push(node);
    else byJob.set(node.job_id, [node]);
  }
  return { nodes, byJob, blockers, upstreamWait };
}

function reportsWait(node: QueueNode): boolean {
  return node.retry?.next_at != null || node.wait != null || node.file_waiting > 0
    || node.provider_waiting.some(({ count }) => count > 0) || node.work_waiting.some(({ count }) => count > 0);
}

/** Depth-first order, with a reference on shared edges so a blocking operation is described once. */
export function blockerRows(graph: QueueGraph, root: QueueNode, limit = Infinity): BlockerRow[] {
  const seen = new Set([root.id]);
  const rows: BlockerRow[] = [];
  const pending: Omit<BlockerRow, 'reference'>[] = [];
  const descend = (from: QueueNode, depth: number) => {
    const edges = graph.blockers.get(from.id) ?? [];
    for (let index = edges.length - 1; index >= 0; index--) {
      pending.push({ from, edge: edges[index]!, depth });
    }
  };
  descend(root, 0);
  while (pending.length > 0 && rows.length < limit) {
    const row = pending.pop()!;
    const node = row.edge.node;
    const reference = seen.has(node.id);
    rows.push({ ...row, reference });
    if (!reference) {
      seen.add(node.id);
      descend(node, row.depth + 1);
    }
  }
  return rows;
}
