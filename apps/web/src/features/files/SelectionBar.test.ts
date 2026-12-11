import { describe, expect, it } from 'vitest';
import { fitActions } from './SelectionBar';

const actions = [
  { id: 'edit', pinned: true },
  { id: 'release' },
  { id: 'tag' },
  { id: 'organize' },
  { id: 'clear', pinned: true },
];
const widths = [100, 120, 110, 100, 80];

describe('fitting the selection actions', () => {
  it('keeps every action when they fit, with no menu', () => {
    expect([...fitActions(actions, widths, 90, 1000)]).toEqual(actions.map(({ id }) => id));
  });

  it('keeps the pinned actions and as many others as fit, in order, and moves the rest into the menu', () => {
    // 90 for the menu + edit 104 + clear 84 + release 124 = 402. Tag would need 114 more.
    const visible = fitActions(actions, widths, 90, 420);
    expect([...visible].sort()).toEqual(['clear', 'edit', 'release']);
  });

  it('does not skip an action to fit a later, narrower one', () => {
    const narrow = fitActions(actions, [100, 300, 40, 40, 80], 90, 400);
    expect([...narrow].sort()).toEqual(['clear', 'edit']);
  });

  it('moves a pinned action into the menu when even the pinned ones do not fit', () => {
    const visible = fitActions(actions, widths, 90, 200);
    expect(visible.has('edit')).toBe(true);
    expect(visible.has('clear')).toBe(false);
    expect([...visible].length).toBe(1);
  });

  it('puts everything into the menu when nothing fits next to it', () => {
    expect(fitActions(actions, widths, 90, 60).size).toBe(0);
  });
});
