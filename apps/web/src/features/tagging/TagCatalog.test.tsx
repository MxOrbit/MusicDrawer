import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createInstance, type i18n } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { en } from '../../i18n/en';
import { createFakeApi, type FakeApiState } from '../../test/fakeApi';
import { ApiError } from '../../api/errors';
import { defaultTaggingOptions } from './options';

function renderApp(
  catalogs: NonNullable<FakeApiState['refinement']>['catalogs'],
  translations?: i18n,
  extra: Partial<FakeApiState> = {},
) {
  window.history.replaceState(null, '', '/');
  const fake = createFakeApi({ jobs: [], items: {}, refinement: { catalogs }, ...extra });
  const mount = () => render(
    <Providers api={fake.api}>
      {translations ? <I18nextProvider i18n={translations}><App /></I18nextProvider> : <App />}
    </Providers>,
  );
  return { ...fake, mount, ...mount() };
}

async function openTagging(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole('button', { name: 'Run on folder' }));
  await user.click(await screen.findByRole('menuitem', { name: 'Tag files', hidden: true }));
  const sources = screen.getByRole('combobox', { name: 'Metadata sources' });
  await waitFor(() => expect(sources).toBeEnabled());
  await waitFor(() => expect(remember()).toBeEnabled());
  return sources;
}

function remember() {
  return screen.getByRole('switch', { name: 'Remember this configuration' });
}

beforeEach(() => window.localStorage.clear());

async function chooseCatalog(user: ReturnType<typeof userEvent.setup>, name: string) {
  const select = screen.getByRole('combobox', { name: 'Metadata sources' });
  if (select.getAttribute('aria-expanded') !== 'true') await user.click(select);
  const listbox = document.getElementById(select.getAttribute('aria-controls') ?? '')!;
  expect(select).toHaveAttribute('aria-expanded', 'true');
  await user.click(within(listbox).getByRole('option', { name, hidden: true }));
  await user.keyboard('{Escape}');
}

describe('manual tag sources and fields', () => {
  it('defaults to MusicBrainz and configured Discogs, with all fields selected', async () => {
    const user = userEvent.setup();
    const catalogs = ['musicbrainz', 'netease', 'discogs'] as const;
    const { api, created } = renderApp([...catalogs]);

    await openTagging(user);
    expect(screen.getByRole('button', { name: 'Remove MusicBrainz' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Move Discogs earlier' })).toBeInTheDocument();
    expect(screen.getByRole('checkbox', { name: 'Select all fields' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Prefer cached source data' })).toBeChecked();
    expect(remember()).toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([{ kind: 'tag', directory: '', remember_configuration: true, tagging: defaultTaggingOptions(catalogs) }]));
    expect(await api.getJobConfiguration({ kind: 'tag' })).toEqual({ source_directory: '', config: { kind: 'tag', tagging: defaultTaggingOptions(catalogs) } });
  });

  it('submits the exact source order and chosen fields without remembering them', async () => {
    const user = userEvent.setup();
    const { api, created } = renderApp(['musicbrainz', 'netease']);

    await openTagging(user);
    await user.click(remember());
    await chooseCatalog(user, 'NetEase Cloud Music');
    await user.click(screen.getByRole('button', { name: 'Move NetEase Cloud Music earlier' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select all fields' }));
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();
    await user.click(screen.getByRole('checkbox', { name: 'Lyrics' }));
    await user.click(screen.getByRole('checkbox', { name: 'Cover art' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([{
      kind: 'tag',
      directory: '',
      remember_configuration: false,
      tagging: { catalogs: ['netease', 'musicbrainz'], fields: ['lyrics', 'artwork'], match_mode: 'strict', overwrite: false, prefer_cache: true },
    }]));
    expect(await api.getJobConfiguration({ kind: 'tag' })).toEqual({ config: null });
  });

  it('restores all tag options and the disabled switch after remounting', async () => {
    const user = userEvent.setup();
    const { api, created, mount, unmount } = renderApp(['musicbrainz', 'netease']);
    const saved = {
      catalogs: ['netease', 'musicbrainz'],
      fields: ['lyrics'],
      match_mode: 'relaxed',
      overwrite: true,
      prefer_cache: false,
    };

    await openTagging(user);
    expect(screen.getAllByRole('switch', { name: 'Remember this configuration' })).toHaveLength(1);
    await chooseCatalog(user, 'NetEase Cloud Music');
    await user.click(screen.getByRole('button', { name: 'Move NetEase Cloud Music earlier' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select all fields' }));
    await user.click(screen.getByRole('checkbox', { name: 'Lyrics' }));
    await user.click(screen.getByRole('radio', { name: 'Relaxed' }));
    await user.click(screen.getByRole('checkbox', { name: 'Overwrite existing tags' }));
    await user.click(screen.getByRole('checkbox', { name: 'Prefer cached source data' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created[0]).toMatchObject({ remember_configuration: true, tagging: saved }));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Start tagging' })).not.toBeInTheDocument());

    await openTagging(user);
    await user.click(remember());
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    unmount();
    mount();
    await openTagging(user);
    expect(remember()).not.toBeChecked();
    expect(screen.getByRole('button', { name: 'Move MusicBrainz earlier' })).toBeInTheDocument();
    expect(screen.getByRole('checkbox', { name: 'Lyrics' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Cover art' })).not.toBeChecked();
    expect(screen.getByRole('radio', { name: 'Relaxed' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Overwrite existing tags' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Prefer cached source data' })).not.toBeChecked();

    await user.click(screen.getByRole('radio', { name: 'Strict' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created[1]).toMatchObject({
      remember_configuration: false, tagging: { ...saved, match_mode: 'strict' },
    }));
    expect(await api.getJobConfiguration({ kind: 'tag' })).toEqual({ source_directory: '', config: { kind: 'tag', tagging: saved } });
  });

  it('keeps the saved configuration when the form is cancelled or submission fails', async () => {
    const user = userEvent.setup();
    const config = { kind: 'tag' as const, tagging: { ...defaultTaggingOptions(), match_mode: 'relaxed' as const } };
    const { api, created } = renderApp(['musicbrainz'], undefined, {
      jobConfigurations: [{ directory: '', config }],
      createFailure: new ApiError(500, 'internal', 'Boom'),
    });
    await openTagging(user);
    await user.click(screen.getByRole('radio', { name: 'Strict' }));
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(created).toHaveLength(0);

    await openTagging(user);
    expect(screen.getByRole('radio', { name: 'Relaxed' })).toBeChecked();
    await user.click(screen.getByRole('radio', { name: 'Strict' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(/could not be started/);
    expect(created[0]).toMatchObject({ remember_configuration: true, tagging: { match_mode: 'strict' } });
    expect(await api.getJobConfiguration({ kind: 'tag' })).toEqual({ source_directory: '', config });
  });

  it('runs with default sources when the saved configuration cannot be read', async () => {
    const user = userEvent.setup();
    const { created } = renderApp(['musicbrainz'], undefined, { jobConfigurationFailure: new ApiError(500, 'internal', 'Boom') });
    await openTagging(user);
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created[0]).toMatchObject({
      remember_configuration: true, tagging: defaultTaggingOptions(),
    }));
  });

  it('shows an unavailable remembered source and allows it to be removed', async () => {
    const user = userEvent.setup();
    const { created } = renderApp(['musicbrainz'], undefined, { jobConfigurations: [{ directory: '', config: { kind: 'tag', tagging: { ...defaultTaggingOptions(), catalogs: ['discogs'] } } }] });

    await openTagging(user);
    expect(await screen.findByRole('alert')).toHaveTextContent('Unavailable sources: Discogs.');
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();

    await user.click(screen.getByRole('button', { name: 'Remove Discogs' }));
    expect(screen.getByText('Choose at least one source.')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();
    await chooseCatalog(user, 'MusicBrainz');
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([expect.objectContaining({ tagging: defaultTaggingOptions(), remember_configuration: true })]));
  });

  it('updates the displayed source name on language change and still submits its catalog ID', async () => {
    const translations = createInstance();
    await translations.init({
      lng: 'en',
      fallbackLng: 'en',
      resources: {
        en: { translation: en },
        zh: { translation: { catalogNames: { netease: '网易云音乐' } } },
      },
    });
    const user = userEvent.setup();
    const { created } = renderApp(['musicbrainz', 'netease'], translations);

    await openTagging(user);
    await chooseCatalog(user, 'NetEase Cloud Music');
    await act(async () => { await translations.changeLanguage('zh'); });
    await user.click(screen.getByRole('button', { name: 'Move 网易云音乐 earlier' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([
      { kind: 'tag', directory: '', remember_configuration: true, tagging: { ...defaultTaggingOptions(), catalogs: ['netease', 'musicbrainz'] } },
    ]));
  });
});

it('preserves the write setting across a slow read and remembers the edited rule copy on submission', async () => {
  const user = userEvent.setup();
  const tagging = { ...defaultTaggingOptions(), overwrite: true };
  const copy = { kind: 'tag' as const, tagging };
  const { api, created, configurationRequests } = renderApp(['musicbrainz'], undefined, {
    rules: [{ id: 'rule-1', name: 'Overwrite tags', version: 2, config: copy }],
    jobConfigurations: [{ directory: '', config: { kind: 'tag', tagging: { ...tagging, overwrite: false, match_mode: 'relaxed' } } }],
  });
  const read = api.getJobConfiguration;
  let release!: () => void;
  const gate = new Promise<void>((resolve) => { release = resolve; });
  vi.spyOn(api, 'getJobConfiguration').mockImplementation(async (scope) => {
    const saved = await read(scope);
    await gate;
    return saved;
  });
  await user.click(await screen.findByRole('button', { name: 'Run on folder' }));
  await user.click(await screen.findByRole('menuitem', { name: 'Tag files', hidden: true }));
  await waitFor(() => expect(configurationRequests).toHaveLength(1));
  await user.click(remember());
  expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();
  await act(async () => release());
  await waitFor(() => expect(screen.getByRole('radio', { name: 'Relaxed' })).toBeChecked());
  expect(remember()).not.toBeChecked();
  await user.click(await screen.findByLabelText(appI18n.t('rules.load'), { selector: 'input' }));
  await user.click(await screen.findByRole('option', { name: 'Overwrite tags', hidden: true }));
  await screen.findByText(appI18n.t('rules.copied', { name: 'Overwrite tags', version: 2 }));

  expect(remember()).not.toBeChecked();
  expect(screen.getByRole('checkbox', { name: 'Overwrite existing tags' })).toBeChecked();
  expect(screen.getByRole('radio', { name: 'Strict' })).toBeChecked();
  await user.click(remember());
  await user.click(screen.getByRole('checkbox', { name: 'Prefer cached source data' }));
  const revised = { ...tagging, prefer_cache: false };
  await user.click(screen.getByRole('button', { name: 'Start tagging' }));
  await waitFor(() => expect(created[0]).toMatchObject({ tagging: revised, remember_configuration: true }));
  expect(await api.getJobConfiguration({ kind: 'tag' })).toEqual({ source_directory: '', config: { kind: 'tag', tagging: revised } });
  expect((await api.getRule('rule-1')).config).toEqual(copy);
});
