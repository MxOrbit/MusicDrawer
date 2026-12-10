import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import type { ViewerFile } from '../../api/client';
import { Providers } from '../../app/Providers';
import { makeGroup } from '../../test/duplicates';
import { createFakeApi, makeItem, makeJob } from '../../test/fakeApi';
import { DuplicateGroupCard } from '../duplicates/DuplicateGroupCard';
import { ItemList } from '../jobs/ItemList';
import { useSelection } from '../jobs/useSelection';
import { LibraryFiles } from '../library/LibraryFiles';

const path = 'Library/Disc 1/A & B.wav';
const oldPath = 'Inbox/old.wav';
const file: ViewerFile = {
  path,
  revision: 'current-revision',
  media: { title: 'Current title', has_cover: true, album: 'Current album', track: 2 },
  format: 'WAV',
  size: 160_000,
  duration_ms: 10_000,
  channels: 1,
  sample_rate: 8_000,
  bit_depth: 16,
};

describe('file viewer entry points', () => {
  it('reads the current path and tags for a moved job result and returns focus with its checkbox intact', async () => {
    const user = userEvent.setup();
    const job = makeJob({ kind: 'archive_tracks', updated: 1 });
    const item = makeItem(0, {
      path: oldPath, actual_path: path, status: 'updated', reason: null, missing: [],
      media: { title: 'Historical title', has_cover: false },
    });
    const { api } = createFakeApi({ jobs: [job], items: { [job.id]: [item] }, viewerFiles: { [path]: file } });
    const getFile = vi.spyOn(api, 'getViewerFile');

    function JobItems() {
      const { selection, toggle, addMany } = useSelection();
      return (
        <ItemList job={job} reason="" selection={selection} onToggle={toggle} onRangeSelect={addMany} />
      );
    }
    render(<Providers api={api}><JobItems /></Providers>);

    const check = await screen.findByRole('checkbox', { name: 'Select A & B.wav' });
    await user.click(check);
    const trigger = screen.getByRole('button', { name: 'View A & B.wav' });
    await user.click(trigger);
    const dialog = await screen.findByRole('dialog', { name: 'A & B.wav' });
    const details = within(dialog);
    expect(await details.findByText('Current title')).toBeInTheDocument();
    expect(details.getByRole('button', { name: 'Edit tags' })).toBeInTheDocument();
    expect(details.queryByText('Historical title')).not.toBeInTheDocument();
    expect(details.getByRole('textbox', { name: 'Path relative to the music library' })).toHaveValue(path);
    expect(getFile).toHaveBeenCalledWith(path, expect.any(AbortSignal));
    expect(details.getByRole('img', { name: 'Embedded cover of A & B.wav' })).toHaveAttribute('src', api.viewerCoverUrl(path, file.revision));
    const audio = details.getByLabelText('Audio preview');
    expect(audio).toHaveAttribute('controls');
    expect(audio).toHaveAttribute('preload', 'none');
    expect(audio).not.toHaveAttribute('autoplay');
    expect(audio).toHaveAttribute('src', api.viewerAudioUrl(path, file.revision));
    await user.click(details.getByRole('button', { name: 'Copy path' }));
    expect(await navigator.clipboard.readText()).toBe(path);

    await user.keyboard('{Escape}');
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(check).toBeChecked();
    expect(audio).not.toBeInTheDocument();
  });

  it('keeps the library selection and scroll position when previewing a different file', async () => {
    const user = userEvent.setup();
    const onEditFiles = vi.fn();
    const current = 'Inbox/Current.wav';
    const { api } = createFakeApi({
      jobs: [],
      items: {},
      libraryFiles: [oldPath, current],
      viewerFiles: { [current]: { ...file, path: current } },
    });
    render(
      <Providers api={api}>
        <LibraryFiles directory="Inbox" onEditFiles={onEditFiles} />
      </Providers>,
    );

    const trigger = await screen.findByRole('button', { name: `View ${current}` });
    await user.click(screen.getByRole('checkbox', { name: `Select ${oldPath}` }));
    const scroller = within(screen.getByRole('region', { name: 'Files' })).getByRole('list');
    scroller.scrollTop = 20;
    await user.click(trigger);
    await user.click(await screen.findByRole('button', { name: 'Close file viewer' }));

    await waitFor(() => expect(trigger).toHaveFocus());
    expect(scroller.scrollTop).toBe(20);
    expect(screen.getByRole('checkbox', { name: `Select ${oldPath}` })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: `Select ${current}` })).not.toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Edit tags of 1 file' }));
    expect(onEditFiles).toHaveBeenCalledWith([oldPath]);
  });

  it('opens a duplicate copy without changing the deletion selection and shows a missing file', async () => {
    const user = userEvent.setup();
    const job = makeJob({ kind: 'find_duplicates' });
    const group = makeGroup([path, oldPath], [[path, oldPath, 'identical_file']], { recommended: path });
    const { api } = createFakeApi({ jobs: [job], items: {}, viewerFiles: { [path]: file } });
    render(<Providers api={api}><DuplicateGroupCard job={job} group={group} filter="all" /></Providers>);

    const check = screen.getByRole('checkbox', { name: 'Delete copy 2' });
    expect(check).toBeChecked();
    const trigger = screen.getByRole('button', { name: 'View old.wav' });
    await user.click(trigger);
    expect(await screen.findByText('This file is unavailable.')).toBeInTheDocument();
    await user.keyboard('{Escape}');

    await waitFor(() => expect(trigger).toHaveFocus());
    expect(check).toBeChecked();
  });
});
