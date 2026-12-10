import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createInstance, type i18n } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { beforeEach, describe, expect, it } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { en } from '../../i18n/en';
import { createFakeApi, makeSource, type FakeApiState } from '../../test/fakeApi';

function renderApp(state: FakeApiState, translations?: i18n) {
  window.history.replaceState(null, '', '/');
  const fake = createFakeApi(state);
  render(
    <Providers api={fake.api}>
      {translations ? (
        <I18nextProvider i18n={translations}>
          <App />
        </I18nextProvider>
      ) : (
        <App />
      )}
    </Providers>,
  );
  return fake;
}

async function chooseCatalog(user: ReturnType<typeof userEvent.setup>, scope: HTMLElement | typeof document.body, name: string) {
  const select = within(scope).getByRole('combobox', { name: 'Tag source' });
  await user.click(select);
  const listbox = document.getElementById(select.getAttribute('aria-controls') ?? '') as HTMLElement;
  await user.click(within(listbox).getByRole('option', { name, hidden: true }));
}

describe('tag source selection', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('shows no selector while MusicBrainz is the only catalog and keeps the payload unchanged', async () => {
    const user = userEvent.setup();
    const { created } = renderApp({ jobs: [], items: {}, refinement: { catalogs: ['musicbrainz'] } });

    await user.click(await screen.findByRole('radio', { name: 'Tag files' }));
    expect(screen.queryByRole('combobox', { name: 'Tag source' })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([{ kind: 'tag', directory: '', tagging: { match_mode: 'strict', overwrite: false } }]));
  });

  it('sends the chosen catalog, explains how files are matched and remembers the choice', async () => {
    const user = userEvent.setup();
    const { created } = renderApp({
      jobs: [],
      items: {},
      refinement: { catalogs: ['musicbrainz', 'qqmusic', 'netease', 'kugou', 'migu', 'kuwo'] },
    });

    await user.click(await screen.findByRole('radio', { name: 'Tag files' }));
    expect(await screen.findByRole('combobox', { name: 'Tag source' })).toHaveValue('MusicBrainz');
    expect(screen.queryByText(/current album, title and artist/)).not.toBeInTheDocument();

    await chooseCatalog(user, document.body, 'NetEase Cloud Music');
    expect(screen.getByText(/by title and artist in NetEase Cloud Music/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() =>
      expect(created).toEqual([{ kind: 'tag', directory: '', tagging: { match_mode: 'strict', overwrite: false, catalog: 'netease' } }]),
    );
    expect(JSON.parse(window.localStorage.getItem('musicdrawer.tagging-options') ?? '{}')).toMatchObject({ catalog: 'netease' });
  });

  it('puts MusicBrainz and Discogs first among the available catalogs', async () => {
    const user = userEvent.setup();
    renderApp({ jobs: [], items: {}, refinement: { catalogs: ['musicbrainz', 'qqmusic', 'netease', 'kugou', 'migu', 'kuwo', 'discogs'] } });

    await user.click(await screen.findByRole('radio', { name: 'Tag files' }));
    const select = await screen.findByRole('combobox', { name: 'Tag source' });
    await user.click(select);
    const listbox = document.getElementById(select.getAttribute('aria-controls') ?? '') as HTMLElement;
    expect(within(listbox).getAllByRole('option', { hidden: true }).map((option) => option.textContent)).toEqual([
      'MusicBrainz',
      'Discogs',
      'QQ Music',
      'NetEase Cloud Music',
      'KuGou Music',
      'Migu Music',
      'Kuwo Music',
    ]);
  });

  it('updates the selected catalog label when the language changes and still submits its ID', async () => {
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
    const { created } = renderApp({ jobs: [], items: {}, refinement: { catalogs: ['musicbrainz', 'netease'] } }, translations);

    await user.click(await screen.findByRole('radio', { name: 'Tag files' }));
    await screen.findByRole('combobox', { name: 'Tag source' });
    await chooseCatalog(user, document.body, 'NetEase Cloud Music');

    await act(async () => {
      await translations.changeLanguage('zh');
    });
    expect(screen.getByRole('combobox', { name: 'Tag source' })).toHaveValue('网易云音乐');
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([
      { kind: 'tag', directory: '', tagging: { match_mode: 'strict', overwrite: false, catalog: 'netease' } },
    ]));
  });

  it('keeps a remembered catalog that the server does not offer and says so', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem(
      'musicdrawer.tagging-options',
      JSON.stringify({ match_mode: 'strict', overwrite: false, catalog: 'discogs' }),
    );
    const { created } = renderApp({ jobs: [], items: {}, refinement: { catalogs: ['musicbrainz', 'qqmusic'] } });

    await user.click(await screen.findByRole('radio', { name: 'Tag files' }));
    expect(await screen.findByRole('combobox', { name: 'Tag source' })).toHaveValue('Discogs (not available)');
    expect(screen.getByRole('alert')).toHaveTextContent('Discogs is not available on this server. The saved choice is kept.');
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() =>
      expect(created).toEqual([{ kind: 'tag', directory: '', tagging: { match_mode: 'strict', overwrite: false, catalog: 'discogs' } }]),
    );
  });
});

describe('tag source of saved sources', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  const savedSource = (catalog: 'qqmusic' | 'discogs') =>
    makeSource({ action: { kind: 'tag', tagging: { match_mode: 'relaxed', overwrite: true, catalog } } });

  it('labels the source and flags a catalog the server does not offer', async () => {
    renderApp({ jobs: [], items: {}, sources: [savedSource('discogs')], refinement: { catalogs: ['musicbrainz', 'qqmusic'] } });
    window.history.replaceState(null, '', '/?view=sources');
    const user = userEvent.setup();
    await user.click(await screen.findByRole('button', { name: 'Sources' }));

    expect(await screen.findByText(/Tag files · Discogs/)).toBeInTheDocument();
    expect(await screen.findByText('Tag source not available on this server')).toBeInTheDocument();
  });

  it('does not flag an available catalog', async () => {
    renderApp({ jobs: [], items: {}, sources: [savedSource('qqmusic')], refinement: { catalogs: ['musicbrainz', 'qqmusic'] } });
    const user = userEvent.setup();
    await user.click(await screen.findByRole('button', { name: 'Sources' }));

    expect(await screen.findByText(/Tag files · QQ Music/)).toBeInTheDocument();
    expect(screen.queryByText('Tag source not available on this server')).not.toBeInTheDocument();
  });

  it('keeps the saved catalog when an unavailable source is edited and saved', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderApp({
      jobs: [],
      items: {},
      sources: [savedSource('discogs')],
      refinement: { catalogs: ['musicbrainz', 'qqmusic'] },
    });
    await user.click(await screen.findByRole('button', { name: 'Sources' }));
    await user.click(await screen.findByRole('button', { name: 'Edit: /Inbox' }));

    const dialog = await screen.findByRole('dialog');
    expect(await within(dialog).findByRole('combobox', { name: 'Tag source' })).toHaveValue('Discogs (not available)');
    await user.click(within(dialog).getByRole('checkbox', { name: /Watch for new and changed files/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() => expect(sourceRequests).toHaveLength(1));
    expect(sourceRequests[0]?.config?.action).toEqual({
      kind: 'tag',
      tagging: { match_mode: 'relaxed', overwrite: true, catalog: 'discogs' },
    });
  });
});
