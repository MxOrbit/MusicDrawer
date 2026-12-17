import { render, screen, within } from '@testing-library/react';
import { expect, it } from 'vitest';
import type { JobStage } from '../../api/types';
import { Providers } from '../../app/Providers';
import { createFakeApi } from '../../test/fakeApi';
import { RunProgress } from './RunProgress';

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
