import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createInstance, type i18n } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { beforeEach, describe, expect, it } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { en } from '../../i18n/en';
import { createFakeApi, type FakeApiState } from '../../test/fakeApi';
import { defaultTaggingOptions, TAGGING_CATALOGS_STORAGE_KEY } from './options';

function renderApp(catalogs: NonNullable<FakeApiState['refinement']>['catalogs'], translations?: i18n) {
  window.history.replaceState(null, '', '/');
  const fake = createFakeApi({ jobs: [], items: {}, refinement: { catalogs } });
  const { unmount } = render(
    <Providers api={fake.api}>
      {translations ? <I18nextProvider i18n={translations}><App /></I18nextProvider> : <App />}
    </Providers>,
  );
  return { ...fake, unmount };
}

async function openTagging(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole('button', { name: 'Run' }));
  await user.click(await screen.findByRole('menuitem', { name: 'Tag files', hidden: true }));
  const sources = screen.getByRole('combobox', { name: 'Metadata sources' });
  await waitFor(() => expect(sources).toBeEnabled());
  return sources;
}

async function chooseCatalog(user: ReturnType<typeof userEvent.setup>, name: string) {
  const select = screen.getByRole('combobox', { name: 'Metadata sources' });
  if (select.getAttribute('aria-expanded') !== 'true') await user.click(select);
  const listbox = document.getElementById(select.getAttribute('aria-controls') ?? '')!;
  expect(select).toHaveAttribute('aria-expanded', 'true');
  await user.click(within(listbox).getByRole('option', { name, hidden: true }));
  await user.keyboard('{Escape}');
}

describe('manual tag sources and fields', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('defaults to MusicBrainz and configured Discogs, with all fields selected', async () => {
    const user = userEvent.setup();
    const catalogs = ['musicbrainz', 'netease', 'discogs'] as const;
    const { created } = renderApp([...catalogs]);

    await openTagging(user);
    expect(screen.getByRole('button', { name: 'Remove MusicBrainz' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Move Discogs earlier' })).toBeInTheDocument();
    expect(screen.getByRole('checkbox', { name: 'Select all fields' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Remember sources and order' })).not.toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([{ kind: 'tag', directory: '', tagging: defaultTaggingOptions(catalogs) }]));
    expect(window.localStorage.getItem(TAGGING_CATALOGS_STORAGE_KEY)).toBeNull();
  });

  it('submits the exact source order and chosen fields only, without remembering them by default', async () => {
    const user = userEvent.setup();
    const { created, unmount } = renderApp(['musicbrainz', 'netease']);

    await openTagging(user);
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
      tagging: { catalogs: ['netease', 'musicbrainz'], fields: ['lyrics', 'artwork'], match_mode: 'strict', overwrite: false },
    }]));
    expect(window.localStorage.getItem(TAGGING_CATALOGS_STORAGE_KEY)).toBeNull();

    unmount();
    renderApp(['musicbrainz', 'netease']);
    await openTagging(user);
    expect(screen.queryByRole('button', { name: 'Remove NetEase Cloud Music' })).not.toBeInTheDocument();
    expect(screen.getByRole('checkbox', { name: 'Select all fields' })).toBeChecked();
  });

  it('remembers only sources in the saved order and returns to defaults after opting out', async () => {
    const user = userEvent.setup();
    const first = renderApp(['musicbrainz', 'discogs', 'netease']);
    await openTagging(user);
    await user.click(screen.getByRole('checkbox', { name: 'Remember sources and order' }));
    await chooseCatalog(user, 'NetEase Cloud Music');
    await user.click(screen.getByRole('button', { name: 'Move NetEase Cloud Music earlier' }));
    await user.click(screen.getByRole('button', { name: 'Move NetEase Cloud Music earlier' }));
    await user.click(screen.getByRole('checkbox', { name: 'Lyrics' }));
    await user.click(screen.getByRole('checkbox', { name: 'Overwrite existing tags' }));
    expect(JSON.parse(window.localStorage.getItem(TAGGING_CATALOGS_STORAGE_KEY)!)).toEqual(['netease', 'musicbrainz', 'discogs']);

    first.unmount();
    const second = renderApp(['musicbrainz', 'discogs', 'netease']);
    await openTagging(user);
    expect(screen.getAllByRole('button', { name: /^Remove / }).map((button) => button.getAttribute('aria-label'))).toEqual([
      'Remove NetEase Cloud Music', 'Remove MusicBrainz', 'Remove Discogs',
    ]);
    expect(screen.getByRole('checkbox', { name: 'Remember sources and order' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Select all fields' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Overwrite existing tags' })).not.toBeChecked();
    await user.click(screen.getByRole('checkbox', { name: 'Remember sources and order' }));
    expect(window.localStorage.getItem(TAGGING_CATALOGS_STORAGE_KEY)).toBeNull();

    second.unmount();
    renderApp(['musicbrainz', 'discogs', 'netease']);
    await openTagging(user);
    expect(screen.queryByRole('button', { name: 'Remove NetEase Cloud Music' })).not.toBeInTheDocument();
  });

  it('shows an unavailable remembered source and allows it to be removed', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem(TAGGING_CATALOGS_STORAGE_KEY, JSON.stringify(['discogs']));
    const { created } = renderApp(['musicbrainz']);

    await openTagging(user);
    expect(screen.getByRole('alert')).toHaveTextContent('Unavailable sources: Discogs.');
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();

    await user.click(screen.getByRole('button', { name: 'Remove Discogs' }));
    expect(screen.getByText('Choose at least one source.')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();
    await chooseCatalog(user, 'MusicBrainz');
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([{ kind: 'tag', directory: '', tagging: defaultTaggingOptions() }]));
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
      { kind: 'tag', directory: '', tagging: { ...defaultTaggingOptions(), catalogs: ['netease', 'musicbrainz'] } },
    ]));
  });
});
