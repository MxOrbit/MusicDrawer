import { render, screen, within } from '@testing-library/react';
import { expect, it } from 'vitest';
import type { JobStage } from '../../api/types';
import { Providers } from '../../app/Providers';
import { createFakeApi } from '../../test/fakeApi';
import { RunProgress } from './RunProgress';

it('estimates only active, measurable stages in the expanded view after warm-up', () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  const stage: JobStage = {
    phase: 'executing', state: 'active', completed: 1280, total: 5000, elapsed_ms: 200000, units_per_second: 6.4,
  };
  const view = (changes: Partial<JobStage>, compact = false, running = true) => (
    <Providers api={api}>
      <RunProgress stages={[{ ...stage, ...changes }]} compact={compact} running={running} />
    </Providers>
  );
  const { rerender } = render(view({}));
  expect(screen.getByText('About 9 min 41 sec left')).toBeInTheDocument();
  for (const next of [
    view({ completed: 0 }), view({ completed: 0, total: 0 }),
    view({ completed: 0, total: 1 }), view({ completed: 1, total: 1 }),
    view({ elapsed_ms: 4999 }), view({ total: null }), view({ units_per_second: 0 }),
    view({ state: 'waiting' }), view({ state: 'finished' }), view({ phase: 'cancelling' }),
    view({}, true), view({}, false, false),
  ]) {
    rerender(next);
    expect(screen.queryByText(/About .* left|Almost done/)).toBeNull();
  }
  rerender(view({ elapsed_ms: 5000, completed: 4999 }));
  expect(screen.getByText('Almost done')).toBeInTheDocument();
  rerender(view({ completed: 5000 }));
  expect(screen.queryByText('Almost done')).toBeNull();
});

it('keeps phase progress mounted when reordered or made indeterminate and settles immediately on cancellation', () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  const executing: JobStage = { phase: 'executing', state: 'active', completed: 80, total: 100, elapsed_ms: 1000, units_per_second: null };
  const enumerating: JobStage = { ...executing, phase: 'enumerating', completed: 120, total: null };
  const cancelling: JobStage = { ...executing, phase: 'cancelling', completed: null, total: null };
  const view = (stages: JobStage[]) => <Providers api={api}><RunProgress stages={stages} /></Providers>;
  const { rerender } = render(view([enumerating, executing]));
  const execution = screen.getByRole('progressbar', { name: 'Processing' });
  const enumeration = screen.getByRole('progressbar', { name: 'Finding files' });
  const fill = () => execution.firstElementChild;
  expect(execution).toHaveAttribute('aria-valuenow', '80');
  expect(fill()).toHaveStyle({ transform: 'scaleX(0.8)' });

  rerender(view([{ ...executing, state: 'waiting' }, enumerating]));
  expect(fill()).toHaveStyle({ transform: 'scaleX(0.8)' });
  rerender(view([executing, enumerating]));
  expect(fill()).toHaveStyle({ transform: 'scaleX(0.8)' });

  rerender(view([{ ...executing, completed: 0 }, enumerating]));
  expect(screen.getByRole('progressbar', { name: 'Processing' })).toBe(execution);
  expect(screen.getByRole('progressbar', { name: 'Finding files' })).toBe(enumeration);
  expect(execution).toHaveAttribute('aria-valuenow', '0');
  expect(execution).toHaveAttribute('aria-valuetext', expect.stringContaining('0 / 100 confirmed'));
  expect(fill()).toHaveStyle({ transform: 'scaleX(0.8)' });

  rerender(view([{ ...executing, completed: 7, total: null, state: 'waiting' }, enumerating]));
  expect(screen.getByRole('progressbar', { name: 'Processing' })).toBe(execution);
  expect(execution).toBeEmptyDOMElement();
  expect(execution).not.toHaveAttribute('aria-valuenow');
  expect(execution).not.toHaveAttribute('aria-valuemax');
  expect(execution).toHaveAttribute('aria-valuetext', '7 confirmed · Waiting');
  expect(within(execution.closest('li')!).getByText('7 confirmed')).toBeInTheDocument();

  rerender(view([{ ...executing, completed: 25 }, cancelling]));
  expect(screen.getByRole('progressbar', { name: 'Processing' })).toBe(execution);
  expect(execution).toHaveAttribute('aria-valuenow', '25');
  expect(fill()).toHaveStyle({ transform: 'scaleX(0.25)' });
  rerender(view([{ ...executing, completed: 26 }, cancelling]));
  expect(fill()).toHaveStyle({ transform: 'scaleX(0.26)' });
  rerender(view([{ ...executing, completed: 26, state: 'finished' }]));
  expect(screen.queryByRole('progressbar', { name: 'Processing' })).toBeNull();
  expect(screen.getByText('26 / 100 confirmed')).toBeInTheDocument();
});
