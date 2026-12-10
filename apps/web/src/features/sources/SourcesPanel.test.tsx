import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/errors';
import { Providers } from '../../app/Providers';
import { createFakeApi, makeSource } from '../../test/fakeApi';
import { TAGGING_CATALOGS_STORAGE_KEY, defaultTaggingOptions } from '../tagging/options';
import { SourcesPanel } from './SourcesPanel';

function renderSources(state: Partial<Parameters<typeof createFakeApi>[0]> = {}) {
  window.history.replaceState(null, '', '/?view=sources');
  const fake = createFakeApi({ jobs: [], items: {}, directories: { '': ['Inbox'] }, ...state });
  const onJobStarted = vi.fn();
  render(
    <Providers api={fake.api}>
      <SourcesPanel onJobStarted={onJobStarted} />
    </Providers>,
  );
  return { ...fake, onJobStarted };
}

async function chooseFolder(user: ReturnType<typeof userEvent.setup>, folder: string) {
  await user.click(screen.getByRole('button', { name: 'Browse…' }));
  const picker = await screen.findByRole('dialog', { name: 'Choose a folder' });
  await user.click(await within(picker).findByRole('button', { name: `Open ${folder}` }));
  await user.click(await within(picker).findByRole('button', { name: `Use ${folder}` }));
  await waitFor(() => expect(screen.getByRole('textbox', { name: 'Folder' })).toHaveValue(`/${folder}`));
}

async function openRule(user: ReturnType<typeof userEvent.setup>, dialog: HTMLElement, name: string) {
  const toggle = within(dialog).getByRole('button', { name: new RegExp(`^${name} `) });
  await user.click(toggle);
  const panelId = toggle.getAttribute('aria-controls');
  expect(panelId).not.toBeNull();
  const panel = document.getElementById(panelId!);
  expect(panel).not.toBeNull();
  return within(panel!);
}

async function clickAdd(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole('button', { name: 'Add folder' }));
  return screen.findByRole('dialog', { name: 'Add folder' });
}

describe('folder automation', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('adds a folder with no automation and runs a manual scan independently', async () => {
    const user = userEvent.setup();
    const { sourceRequests, onJobStarted } = renderSources();
    const dialog = await clickAdd(user);
    expect(within(dialog).getByRole('checkbox', { name: 'Watch for file changes' })).not.toBeChecked();
    expect(within(dialog).getAllByText('Disabled')).toHaveLength(7);
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));
    expect(within(dialog).getByText('Choose a folder.')).toBeVisible();

    await chooseFolder(user, 'Inbox');
    expect(within(dialog).getByText(/These rules will apply here/)).toBeVisible();
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));
    expect(await screen.findByRole('heading', { name: '/Inbox' })).toBeVisible();
    expect(sourceRequests).toEqual([
      { method: 'create', config: { directory: 'Inbox', watch: false, grace_seconds: 300, actions: [] } },
    ]);

    await user.click(screen.getByRole('button', { name: 'Scan now' }));
    await waitFor(() => expect(onJobStarted).toHaveBeenCalledWith(expect.objectContaining({ kind: 'scan' })));
    expect(sourceRequests.at(-1)).toEqual({ method: 'scan', id: 'source-1' });
  });

  it('keeps schedules per task and allows duplicates on a schedule only', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ sources: [makeSource()] });
    await user.click(await screen.findByRole('link', { name: '/Inbox' }));
    await user.click(screen.getByRole('button', { name: 'Edit' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit folder automation' });
    const scan = await openRule(user, dialog, 'Library scan');
    await user.click(scan.getByRole('checkbox', { name: 'Enable Library scan' }));
    const add = scan.getByRole('button', { name: 'Add time' });
    await user.click(add);
    await user.click(add);
    await user.click(add);
    const [first, second] = scan.getAllByLabelText('Time', { exact: true });
    fireEvent.change(first!, { target: { value: '04:30' } });
    fireEvent.change(second!, { target: { value: '14:00' } });
    await user.click(scan.getAllByRole('button', { name: 'Remove time' })[2]!);
    const duplicate = await openRule(user, dialog, 'Find duplicates');
    expect(duplicate.getAllByRole('checkbox')).toHaveLength(2);
    expect(duplicate.getByText(/Deletion requires your confirmation/)).toBeVisible();
    expect(duplicate.getByText('No schedule')).toBeVisible();
    await user.click(duplicate.getByRole('checkbox', { name: 'Enable Find duplicates' }));
    await user.click(duplicate.getByRole('button', { name: 'Add time' }));
    fireEvent.change(duplicate.getByLabelText('Time', { exact: true }), { target: { value: '18:00' } });
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));

    await waitFor(() => expect(sourceRequests[0]).toMatchObject({
      method: 'update',
      config: { actions: [
        { action: { kind: 'scan' }, enabled: true, on_discovery: false, schedules: [{ time: '04:30' }, { time: '14:00' }] },
        { action: { kind: 'find_duplicates', duplicates: { include_weak: false } }, enabled: true, on_discovery: false, schedules: [{ time: '18:00' }] },
      ] },
    }));
  }, 15_000);

  it('queues existing music only when requested explicitly, using folder defaults instead of remembered manual order', async () => {
    window.localStorage.setItem(TAGGING_CATALOGS_STORAGE_KEY, '["discogs","musicbrainz"]');
    const user = userEvent.setup();
    const { sourceRequests, onJobStarted } = renderSources({ refinement: { catalogs: ['musicbrainz', 'discogs'] } });
    const dialog = await clickAdd(user);
    await chooseFolder(user, 'Inbox');
    const tag = await openRule(user, dialog, 'Tag files');
    const existing = tag.getByRole('checkbox', { name: /Also tag already imported music/ });
    expect(existing).not.toBeChecked();
    expect(tag.getByRole('checkbox', { name: /Tag new files when a scan discovers them/ })).not.toBeChecked();
    await user.click(existing);
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));

    await waitFor(() => expect(onJobStarted).toHaveBeenCalledWith(expect.objectContaining({ kind: 'tag' })));
    expect(sourceRequests).toEqual([
      {
        method: 'create',
        config: {
          directory: 'Inbox',
          watch: false,
          grace_seconds: 300,
          actions: [{
            action: { kind: 'tag', tagging: defaultTaggingOptions(['musicbrainz', 'discogs']) },
            enabled: false,
            schedules: [],
            on_discovery: false,
            scope: 'incremental',
          }],
        },
      },
      { method: 'backfill', id: 'source-1' },
    ]);
  });

  it('reports a failed backfill separately and retries it without saving the folder again', async () => {
    const user = userEvent.setup();
    const state = {
      jobs: [],
      items: {},
      directories: { '': ['Inbox'] },
      backfillFailure: new ApiError(400, 'source_action_unavailable', 'missing tag rule'),
    };
    const { sourceRequests, onJobStarted } = renderSources(state);
    const dialog = await clickAdd(user);
    await chooseFolder(user, 'Inbox');
    const tag = await openRule(user, dialog, 'Tag files');
    await user.click(tag.getByRole('checkbox', { name: /Also tag already imported music/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));
    expect(await within(dialog).findByText(/Settings saved. The one-time tagging job could not be queued/)).toBeVisible();

    await user.click(within(dialog).getByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(sourceRequests.map(({ method }) => method)).toEqual(['create', 'backfill', 'backfill']));
    expect(onJobStarted).not.toHaveBeenCalled();
  });

  it('previews nested scope before saving and links the parent and child details afterwards', async () => {
    const user = userEvent.setup();
    renderSources({
      sources: [makeSource({ directory: 'Inbox/Jazz' }, 'child'), makeSource({ directory: '' }, 'root')],
    });
    const dialog = await clickAdd(user);
    await chooseFolder(user, 'Inbox');
    expect(within(dialog).getByText(/After saving, \/Inbox will use these rules/)).toBeVisible();
    expect(within(dialog).getByText('/Inbox/Jazz')).toBeVisible();
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));

    expect(await screen.findByRole('heading', { name: '/Inbox' })).toBeVisible();
    expect(screen.getByText('Separately managed subfolders')).toBeVisible();
    await user.click(screen.getByRole('link', { name: '/Inbox/Jazz' }));
    expect(await screen.findByRole('heading', { name: '/Inbox/Jazz' })).toBeVisible();
    expect(screen.getByText('Independent of parent folder')).toBeVisible();
    await user.click(screen.getByRole('link', { name: '/Inbox' }));
    expect(await screen.findByRole('heading', { name: '/Inbox' })).toBeVisible();
  });
});
