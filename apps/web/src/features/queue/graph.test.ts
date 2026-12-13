import { describe, expect, it } from 'vitest';
import { makeJob, makeQueueNode } from '../../test/fakeApi';
import { blockerRows, indexQueue } from './graph';

describe('queue graph', () => {
  it('keeps wire order and traces shared predecessors without retaining removed nodes', () => {
    const node = (id: string, blockers: string[], status: 'queued' | 'running' | 'cancelled' = 'queued') =>
      makeQueueNode(makeJob({ id, status }), { blockers: blockers.map((id) => ({ id, path: 'Albums', blocking_path: '' })) });
    const first = node('c', [], 'running');
    const cancelled = node('x', [], 'cancelled');
    const left = node('a', ['c', 'x']);
    const right = node('b', ['c']);
    const last = node('d', ['a', 'b']);
    const graph = indexQueue([first, cancelled, left, right, last]);
    expect(graph.nodes.map(({ id }) => id)).toEqual(['c', 'a', 'b', 'd']);
    expect(blockerRows(graph, last).map(({ edge, depth, reference }) => [edge.node.id, depth, reference])).toEqual([
      ['a', 0, false], ['c', 1, false], ['b', 0, false], ['c', 1, true],
    ]);
    expect(graph.blockers.get('a')?.map(({ node }) => node.id)).toEqual(['c']);
    expect(graph.blockers.get('b')?.map(({ node }) => node.id)).toEqual(['c']);
  });
});
