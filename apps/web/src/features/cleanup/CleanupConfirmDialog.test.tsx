import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import type { CleanupCandidate, CleanupOperation, CleanupRequest } from '../../api/cleanup';
import { Providers } from '../../app/Providers';
import { en } from '../../i18n/en';
import { createFakeApi } from '../../test/fakeApi';
import { CleanupConfirmDialog } from './CleanupConfirmDialog';
import { snapshotCleanup } from './confirmation';
import type { CleanupMemberSelection } from './view';

it('freezes logical targets, omitting members covered by selected folders', () => {
  const members: CleanupMemberSelection[] = [
    { candidate: 'album', id: 'cover', path: 'album/cover.jpg', kind: 'file' },
    { candidate: 'other', id: 'disc', path: 'other/Disc 1', kind: 'directory' },
    { candidate: 'other', id: 'lyrics', path: 'other/Disc 1/song.lrc', kind: 'file' },
    { candidate: 'other', id: 'links', path: 'other/Disc 12', kind: 'symlink' },
  ];
  const snapshot = snapshotCleanup(['album', 'from-another-page', 'album'], members, []);
  expect(snapshot.request.items).toEqual([
    { candidate_id: 'album' },
    { candidate_id: 'from-another-page' },
    { candidate_id: 'other', member_id: 'disc' },
    { candidate_id: 'other', member_id: 'links' },
  ]);
  expect(snapshot.paths).toEqual(['other/Disc 1', 'other/Disc 12']);
  expect(snapshot.unknownPaths).toBe(2);
});

it('guards the confirmation and retries an uncertain response with the same request ID and target', async () => {
  const link: CleanupCandidate = {
    id: 'broken-link', path: 'Inbox/link.flac', kind: 'symlink', preview: 'symlink',
    selectable: true, categories: ['invalid_symlink'], member_count: 0, findings: [], status: 'pending',
  };
  const receipt: CleanupOperation = {
    id: 'operation-1', status: 'queued', cancel_requested: false, total: 1, processed: 0,
    cleaned: 0, deferred: 0, invalidated: 0, failed: 0, freed_bytes: 0, created_at: 0,
  };
  const requests: CleanupRequest[] = [];
  let rejectFirstAttempt: (error: Error) => void = () => undefined;
  const fake = createFakeApi({ jobs: [], items: {} });
  fake.api.startCleanupOperation = (_jobId, request) => {
    requests.push(request);
    return requests.length === 1
      ? new Promise((_, reject) => { rejectFirstAttempt = reject; })
      : Promise.resolve(receipt);
  };
  const accept = vi.fn();

  render(
    <Providers api={fake.api}>
      <CleanupConfirmDialog jobId="scan" selection={snapshotCleanup([link.id], [], [link])}
        onAccept={accept} onClose={vi.fn()} />
    </Providers>,
  );

  const dialog = within(await screen.findByRole('dialog', { name: en.cleanup.confirmTitle }));
  expect(dialog.getByText(en.cleanup.removesLink)).toBeVisible();
  expect(dialog.queryByText(en.cleanup.editsEmbeddedLyrics)).toBeNull();
  const confirm = dialog.getByRole('button', { name: en.cleanup.confirmSubmit });
  fireEvent.click(confirm);
  fireEvent.click(confirm);
  await waitFor(() => expect(requests).toHaveLength(1));
  rejectFirstAttempt(new TypeError('Connection closed'));
  expect(await dialog.findByText(en.cleanup.submitFailed)).toBeVisible();

  fireEvent.click(confirm);
  await waitFor(() => expect(accept).toHaveBeenCalledOnce());
  expect(requests).toEqual([requests[0], requests[0]]);
  expect(requests[0]?.request_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  expect(requests[0]?.items).toEqual([{ candidate_id: link.id }]);
});
