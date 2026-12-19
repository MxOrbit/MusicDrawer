import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { Providers } from '../../app/Providers';
import { en } from '../../i18n/en';
import { createFakeApi } from '../../test/fakeApi';
import { CleanupReview } from './CleanupReview';

it('inspects the conflict without scheduling recovery and enables settlement when the file state changes', async () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  const observed = { path: 'Album/Track.lrc', workspace: 'Album/.musicdrawer-stage.tmp' };
  const inspect = vi.spyOn(api, 'inspectCleanupOperation')
    .mockResolvedValueOnce([{ ...observed, state: 'destination_occupied' }])
    .mockResolvedValue([{ ...observed, state: 'ready' }]);
  const settle = vi.spyOn(api, 'reviewCleanupOperation').mockResolvedValue(undefined);

  render(<Providers api={api}><CleanupReview jobId="scan" operation="cleanup" /></Providers>);
  expect(await screen.findByText(en.cleanup.reviewState.destination_occupied)).toBeVisible();
  expect(screen.getByText('/Album/Track.lrc')).toBeVisible();
  expect(screen.queryByRole('button', { name: en.cleanup.reviewOperation })).toBeNull();
  expect(settle).not.toHaveBeenCalled();

  fireEvent.click(screen.getByRole('button', { name: en.cleanup.reviewRefresh }));
  const submit = await screen.findByRole('button', { name: en.cleanup.reviewOperation });
  expect(inspect).toHaveBeenCalledTimes(2);
  fireEvent.click(submit);
  await waitFor(() => expect(settle).toHaveBeenCalledExactlyOnceWith('scan', 'cleanup'));
});

it('offers no confirmation after a failed recheck or an empty inspection', async () => {
  const { api } = createFakeApi({ jobs: [], items: {} });
  const inspect = vi.spyOn(api, 'inspectCleanupOperation')
    .mockResolvedValueOnce([{ path: 'Original.lrc', workspace: null, state: 'ready' }])
    .mockRejectedValueOnce(new Error('Inspection failed'))
    .mockResolvedValue([]);

  render(<Providers api={api}><CleanupReview jobId="scan" operation="cleanup" /></Providers>);
  expect(await screen.findByRole('button', { name: en.cleanup.reviewOperation })).toBeVisible();
  const refresh = screen.getByRole('button', { name: en.cleanup.reviewRefresh });
  fireEvent.click(refresh);
  expect(await screen.findByRole('alert')).toHaveTextContent(en.cleanup.reviewFailed);
  expect(screen.queryByRole('button', { name: en.cleanup.reviewOperation })).toBeNull();
  fireEvent.click(refresh);
  expect(await screen.findByText(en.cleanup.recoveryGuide.noEvidence)).toBeVisible();
  expect(screen.queryByRole('button', { name: en.cleanup.reviewOperation })).toBeNull();
  expect(inspect).toHaveBeenCalledTimes(3);
});
