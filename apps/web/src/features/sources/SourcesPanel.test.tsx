import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/errors';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeSource } from '../../test/fakeApi';
import { defaultTaggingOptions } from '../tagging/options';
import { SourcesPanel } from './SourcesPanel';

const actionNames = [
  'Library scan',
  'Tag files',
  'Filename rename',
  'Archive loose tracks',
  'Group into albums',
  'Archive albums',
  'Find duplicates',
];

function renderSources(state: Partial<Parameters<typeof createFakeApi>[0]> = {}) {
  window.history.replaceState(null, '', '/automation');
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

function ruleHeader(dialog: HTMLElement, name: string) {
  return within(dialog).getByRole('button', { name: new RegExp(`^${name}(?: |$)`) });
}

async function openRule(user: ReturnType<typeof userEvent.setup>, dialog: HTMLElement, name: string) {
  const toggle = ruleHeader(dialog, name);
  await user.click(toggle);
  const panelId = toggle.getAttribute('aria-controls');
  expect(panelId).not.toBeNull();
  const panel = document.getElementById(panelId!);
  expect(panel).not.toBeNull();
  const fields = within(panel!);
  await fields.findByRole('checkbox', { name: `Enable ${name}` });
  return fields;
}

function detailRule(name: string) {
  const row = within(screen.getByRole('list', { name: 'Action' })).getAllByRole('listitem')
    .find((item) => within(item).queryByText(name, { exact: true }));
  expect(row).toBeDefined();
  return within(row!);
}

async function clickAdd(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole('button', { name: 'Add folder' }));
  return screen.findByRole('dialog', { name: 'Add folder' });
}

describe('folder automation', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('saves CUE and attachment policies independently per organizing rule and restores them on edit', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ sources: [makeSource()] });
    await user.click(await screen.findByRole('link', { name: '/Inbox' }));
    await user.click(screen.getByRole('button', { name: 'Edit' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit folder automation' });
    const cueName = appI18n.t('fileOrganization.updateCue');
    for (const action of ['Filename rename', 'Archive loose tracks', 'Group into albums', 'Archive albums']) {
      const fields = await openRule(user, dialog, action);
      const cue = fields.getByRole('checkbox', { name: cueName });
      expect(cue).toBeChecked();
      await user.click(cue);
      if (action === 'Archive albums' || action === 'Group into albums') {
        expect(fields.getByRole('radio', { name: appI18n.t('fileOrganization.policy.best') })).toBeChecked();
        expect(fields.getByText(appI18n.t('fileOrganization.policyHint.best'), { exact: true })).toBeVisible();
        if (action === 'Archive albums') await user.click(fields.getByRole('radio', { name: appI18n.t('fileOrganization.policy.keep_all') }));
      }
    }
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(sourceRequests[0]).toMatchObject({ method: 'update', config: { actions: [
      { action: { kind: 'rename', options: { update_cue: false } } },
      { action: { kind: 'archive_tracks', archive: { update_cue: false } } },
      { action: { kind: 'group_albums', group_albums: { update_cue: false } } },
      { action: { kind: 'archive_albums', archive_albums: { update_cue: false, attachment_policy: 'keep_all' } } },
    ] } });
    await user.click(screen.getByRole('button', { name: 'Edit' }));
    const reopened = await screen.findByRole('dialog', { name: 'Edit folder automation' });
    const archive = await openRule(user, reopened, 'Archive albums');
    expect(archive.getByRole('radio', { name: appI18n.t('fileOrganization.policy.keep_all') })).toBeChecked();
    expect(archive.getByRole('checkbox', { name: cueName })).not.toBeChecked();
    const group = await openRule(user, reopened, 'Group into albums');
    expect(group.getByRole('radio', { name: appI18n.t('fileOrganization.policy.best') })).toBeChecked();
  });

  it('saves the default music root with no automation and runs a manual scan independently', async () => {
    const user = userEvent.setup();
    const { sourceRequests, onJobStarted } = renderSources();
    const dialog = await clickAdd(user);
    expect(within(dialog).getByRole('textbox', { name: 'Folder' })).toHaveValue('Music root');
    expect(within(dialog).queryByRole('checkbox', { name: 'Watch for file changes' })).not.toBeInTheDocument();
    for (const name of actionNames) {
      expect(ruleHeader(dialog, name)).toHaveAccessibleName(`${name} No schedule`);
      const panel = await openRule(user, dialog, name);
      expect(panel.getByLabelText(`Enable ${name}`, { exact: true })).toBeChecked();
      expect(panel.queryByLabelText('Time', { exact: true })).not.toBeInTheDocument();
      if (name !== 'Library scan' && name !== 'Find duplicates') {
        const trigger = name === 'Tag files' ? 'Tag new files when a scan discovers them' : 'Run when a scan discovers new files';
        expect(panel.getByLabelText(trigger, { exact: true })).not.toBeChecked();
      }
      if (name === 'Library scan') expect(panel.getByLabelText('Watch for file changes')).not.toBeChecked();
      if (name === 'Archive loose tracks' || name === 'Archive albums') {
        expect(panel.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('Music root');
      }
      if (name === 'Group into albums') {
        expect(panel.getByRole('textbox', { name: 'Albums folder' })).toHaveValue('Music root');
        expect(panel.getByText(appI18n.t('albumPlanning.groupPolicy'))).toBeInTheDocument();
      }
    }
    expect(within(dialog).queryByText('Enabled', { exact: true })).not.toBeInTheDocument();
    expect(within(dialog).queryByText('Disabled', { exact: true })).not.toBeInTheDocument();
    expect(within(dialog).getByText(/These rules will apply here/)).toBeVisible();
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));
    expect(await screen.findByRole('heading', { name: 'Music root' })).toBeVisible();
    expect(screen.queryByText('Enabled', { exact: true })).not.toBeInTheDocument();
    expect(screen.queryByText('Disabled', { exact: true })).not.toBeInTheDocument();
    expect(detailRule('Library scan').getByText('No schedule', { exact: true })).toBeVisible();
    expect(sourceRequests).toEqual([
      { method: 'create', config: { directory: '', watch: false, watch_quiet_seconds: 10, grace_seconds: 300, actions: [] } },
    ]);

    await user.click(screen.getByRole('button', { name: 'Scan now' }));
    await waitFor(() => expect(onJobStarted).toHaveBeenCalledWith(expect.objectContaining({ kind: 'scan' })));
    expect(sourceRequests.at(-1)).toEqual({ method: 'scan', id: 'source-1' });
  });

  it('disables and remembers watch and discovery settings under their own master switches', async () => {
    const user = userEvent.setup();
    renderSources();
    const dialog = await clickAdd(user);
    const scan = await openRule(user, dialog, 'Library scan');
    const tag = await openRule(user, dialog, 'Tag files');
    const scanMaster = scan.getByLabelText('Enable Library scan', { exact: true });
    const tagMaster = tag.getByLabelText('Enable Tag files', { exact: true });
    const watch = scan.getByLabelText('Watch for file changes', { exact: true });
    const discovery = tag.getByLabelText('Tag new files when a scan discovers them', { exact: true });
    await user.click(watch);
    await user.click(discovery);
    expect(ruleHeader(dialog, 'Library scan')).toHaveAccessibleName(/Watching for changes/);
    expect(ruleHeader(dialog, 'Tag files')).toHaveAccessibleName(/Tag new files when a scan discovers them/);

    await user.click(scanMaster);
    expect(watch).toBeDisabled();
    expect(watch).toBeChecked();
    expect(discovery).toBeEnabled();
    expect(ruleHeader(dialog, 'Library scan')).toHaveAccessibleName('Library scan Disabled');
    await user.click(tagMaster);
    expect(discovery).toBeDisabled();
    expect(discovery).toBeChecked();
    expect(ruleHeader(dialog, 'Tag files')).toHaveAccessibleName('Tag files Disabled');
    expect(within(dialog).getAllByText('Disabled', { exact: true })).toHaveLength(2);

    await user.click(scanMaster);
    await user.click(tagMaster);
    expect(watch).toBeEnabled();
    expect(watch).toBeChecked();
    expect(discovery).toBeEnabled();
    expect(discovery).toBeChecked();
    expect(within(dialog).queryByText('Disabled', { exact: true })).not.toBeInTheDocument();
  });

  it('saves only switched-off unconfigured actions in the sparse override', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources();
    const dialog = await clickAdd(user);
    await chooseFolder(user, 'Inbox');
    const rename = await openRule(user, dialog, 'Filename rename');
    const duplicates = await openRule(user, dialog, 'Find duplicates');
    await user.click(rename.getByLabelText('Enable Filename rename', { exact: true }));
    const duplicatesMaster = duplicates.getByLabelText('Enable Find duplicates', { exact: true });
    await user.click(duplicatesMaster);
    await user.click(duplicatesMaster);
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));

    await waitFor(() => expect(sourceRequests).toEqual([{
      method: 'create',
      config: {
        directory: 'Inbox',
        watch: false,
        watch_quiet_seconds: 10,
        grace_seconds: 300,
        actions: [],
        disabled_unconfigured_actions: ['rename'],
      },
    }]));
  });

  it('keeps schedules per task and allows duplicates on a schedule only', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ sources: [makeSource()] });
    await user.click(await screen.findByRole('link', { name: '/Inbox' }));
    await user.click(screen.getByRole('button', { name: 'Edit' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit folder automation' });
    const scan = await openRule(user, dialog, 'Library scan');
    const add = scan.getByRole('button', { name: 'Add time' });
    await user.click(add);
    await user.click(add);
    await user.click(add);
    const [first, second] = scan.getAllByLabelText('Time', { exact: true });
    fireEvent.change(first!, { target: { value: '04:30' } });
    expect(ruleHeader(dialog, 'Library scan')).not.toHaveAccessibleName(/Active schedules: 2/);
    fireEvent.change(second!, { target: { value: '14:00' } });
    await user.click(scan.getAllByRole('button', { name: 'Remove time' })[2]!);
    expect(ruleHeader(dialog, 'Library scan')).toHaveAccessibleName('Library scan Active schedules: 2');
    const duplicate = await openRule(user, dialog, 'Find duplicates');
    expect(duplicate.getByText(/Deletion requires your confirmation/)).toBeVisible();
    expect(duplicate.queryByLabelText('Run when a scan discovers new files')).not.toBeInTheDocument();
    expect(ruleHeader(dialog, 'Find duplicates')).toHaveAccessibleName('Find duplicates No schedule');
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
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    const scanResult = detailRule('Library scan');
    expect(scanResult.getByText('Active schedules: 2', { exact: true })).toBeVisible();
    expect(scanResult.getByText(/^Daily at 04:30/)).toBeVisible();
    expect(scanResult.queryByText('Enabled', { exact: true })).not.toBeInTheDocument();
    expect(detailRule('Tag files').getByText('No schedule', { exact: true })).toBeVisible();

    await user.click(screen.getByRole('button', { name: /^Edit$/ }));
    const reopened = await screen.findByRole('dialog', { name: 'Edit folder automation' });
    expect(ruleHeader(reopened, 'Library scan')).toHaveAccessibleName('Library scan Active schedules: 2');
    const savedScan = await openRule(user, reopened, 'Library scan');
    await user.click(savedScan.getByLabelText('Enable Library scan', { exact: true }));
    expect(ruleHeader(reopened, 'Library scan')).toHaveAccessibleName('Library scan Disabled');
    const [pausedFirst, pausedSecond] = savedScan.getAllByLabelText('Time', { exact: true });
    expect(pausedFirst).toBeDisabled();
    expect(pausedSecond).toBeDisabled();
    expect(pausedFirst).toHaveValue('04:30');
    expect(pausedSecond).toHaveValue('14:00');
    await user.click(within(reopened).getByRole('button', { name: 'Save settings' }));
    await waitFor(() => expect(reopened).not.toBeInTheDocument());
    const pausedScan = detailRule('Library scan');
    expect(pausedScan.getByText('Disabled', { exact: true })).toBeVisible();
    expect(pausedScan.queryByText(/^(?:Enabled|No schedule|Active schedules: \d+)$/)).not.toBeInTheDocument();
    expect(pausedScan.getByText(/Daily at 04:30.*paused/)).toBeVisible();
    expect(pausedScan.getByText(/Daily at 14:00.*paused/)).toBeVisible();
  }, 15_000);

  it('queues existing music only when requested explicitly, using folder defaults instead of remembered manual order', async () => {
    const user = userEvent.setup();
    const { sourceRequests, onJobStarted } = renderSources({
      refinement: { catalogs: ['musicbrainz', 'discogs'] },
      taggingPreference: ['discogs', 'musicbrainz'],
    });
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
          watch_quiet_seconds: 10,
          grace_seconds: 300,
          actions: [{
            action: { kind: 'tag', tagging: defaultTaggingOptions(['musicbrainz', 'discogs']) },
            enabled: true,
            schedules: [],
            on_discovery: false,
            scope: 'incremental',
          }],
        },
      },
      { method: 'backfill', id: 'source-1' },
    ]);
  });

  it('saves cache and matching choices per rule independently of manual preferences', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({
      refinement: { catalogs: ['musicbrainz', 'discogs'] },
      taggingPreference: ['discogs'],
      taggingMatchMode: 'relaxed',
    });
    const dialog = await clickAdd(user);
    await chooseFolder(user, 'Inbox');
    const albums = await openRule(user, dialog, 'Archive albums');
    expect(albums.getByText(appI18n.t('albumPlanning.archivePolicy'))).toBeInTheDocument();
    expect(albums.getByRole('radio', { name: 'Album artist / Album' })).toBeChecked();
    expect(albums.getByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') })).toBeChecked();
    expect(albums.getByRole('radio', { name: 'Strict' })).toBeChecked();
    await user.click(albums.getByRole('radio', { name: 'Relaxed' }));
    expect(albums.queryByRole('checkbox', { name: appI18n.t('archiveAlbums.rememberSources') })).not.toBeInTheDocument();
    await user.click(await albums.findByRole('button', { name: 'Move Discogs earlier' }));
    const cacheName = appI18n.t('sourceCache.prefer');
    expect(albums.getByRole('checkbox', { name: cacheName })).toBeChecked();
    await user.click(albums.getByRole('checkbox', { name: cacheName }));
    const tag = await openRule(user, dialog, 'Tag files');
    expect(tag.getByRole('checkbox', { name: cacheName })).toBeChecked();
    expect(tag.getByRole('radio', { name: 'Strict' })).toBeChecked();
    expect(tag.queryByRole('checkbox', { name: 'Remember sources and order' })).not.toBeInTheDocument();
    await user.click(tag.getByRole('checkbox', { name: cacheName }));
    await user.click(within(dialog).getByRole('button', { name: 'Save settings' }));
    await waitFor(() => expect(sourceRequests).toHaveLength(1));
    expect(sourceRequests[0]).toMatchObject({
      method: 'create',
      config: { actions: [
        { action: { tagging: { prefer_cache: false, catalogs: ['musicbrainz', 'discogs'], match_mode: 'strict' } } },
        { action: { archive_albums: { lookup_release_date: true, prefer_cache: false, catalogs: ['discogs', 'musicbrainz'], match_mode: 'relaxed' } } },
      ] },
    });

    await user.click(await screen.findByRole('button', { name: 'Edit' }));
    const reopened = await screen.findByRole('dialog', { name: 'Edit folder automation' });
    const again = await openRule(user, reopened, 'Archive albums');
    expect(again.getByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') })).toBeChecked();
    expect(again.getByRole('checkbox', { name: cacheName })).not.toBeChecked();
    expect(again.getByRole('radio', { name: 'Relaxed' })).toBeChecked();
    expect(await again.findByRole('button', { name: 'Move MusicBrainz earlier' })).toBeInTheDocument();
    const tagAgain = await openRule(user, reopened, 'Tag files');
    expect(tagAgain.getByRole('checkbox', { name: cacheName })).not.toBeChecked();
    expect(tagAgain.getByRole('radio', { name: 'Strict' })).toBeChecked();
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

  it('opens inside the shell at /automation and shows a started job on its own page', async () => {
    const user = userEvent.setup();
    window.history.replaceState(null, '', '/automation');
    const fake = createFakeApi({
      jobs: [],
      items: {},
      directories: { '': ['Inbox'] },
      sources: [makeSource({ directory: 'Inbox' })],
    });
    render(
      <Providers api={fake.api}>
        <App />
      </Providers>,
    );

    expect(await screen.findByRole('button', { name: 'Add folder' })).toBeVisible();
    expect(screen.getAllByRole('link', { name: 'Folder Automation' })[0]).toHaveAttribute('aria-current', 'page');
    await user.click(await screen.findByRole('link', { name: '/Inbox' }));
    await user.click(await screen.findByRole('button', { name: 'Scan now' }));
    await waitFor(() => expect(window.location.pathname).toMatch(/^\/jobs\//));
  });
});
