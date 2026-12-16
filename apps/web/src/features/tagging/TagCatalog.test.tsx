import { act, render, renderHook, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createInstance, type i18n } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { describe, expect, it, vi } from 'vitest';
import type { TaggingPreferences } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { en } from '../../i18n/en';
import { createFakeApi, type FakeApiState } from '../../test/fakeApi';
import { ApiError } from '../../api/errors';
import { defaultTaggingOptions, type TaggingOptions } from './options';
import { useTaggingOptions } from './useTaggingOptions';

function renderApp(
  catalogs: NonNullable<FakeApiState['refinement']>['catalogs'],
  translations?: i18n,
  extra: Partial<FakeApiState> = {},
) {
  window.history.replaceState(null, '', '/');
  const fake = createFakeApi({ jobs: [], items: {}, refinement: { catalogs }, ...extra });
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
  await waitFor(() => expect(screen.getByRole('checkbox', { name: 'Remember sources and order' })).toBeEnabled());
  return sources;
}

function rememberMode() {
  return screen.getByRole('checkbox', { name: appI18n.t('rules.rememberMode') });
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
  it('defaults to MusicBrainz and configured Discogs, with all fields selected', async () => {
    const user = userEvent.setup();
    const catalogs = ['musicbrainz', 'netease', 'discogs'] as const;
    const { created, taggingPreference } = renderApp([...catalogs]);

    await openTagging(user);
    expect(screen.getByRole('button', { name: 'Remove MusicBrainz' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Move Discogs earlier' })).toBeInTheDocument();
    expect(screen.getByRole('checkbox', { name: 'Select all fields' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Prefer cached source data' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Remember sources and order' })).not.toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([{ kind: 'tag', directory: '', tagging: defaultTaggingOptions(catalogs) }]));
    expect(taggingPreference()).toBeNull();
  });

  it('places the remember checkbox above the source input so an open menu cannot cover it', async () => {
    const user = userEvent.setup();
    renderApp(['musicbrainz', 'netease']);

    const sources = await openTagging(user);
    const remember = screen.getByRole('checkbox', { name: 'Remember sources and order' });
    expect(remember.compareDocumentPosition(sources) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it('submits the exact source order and chosen fields without remembering them', async () => {
    const user = userEvent.setup();
    const { created, taggingPreference } = renderApp(['musicbrainz', 'netease']);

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
      tagging: { catalogs: ['netease', 'musicbrainz'], fields: ['lyrics', 'artwork'], match_mode: 'strict', overwrite: false, prefer_cache: true },
    }]));
    expect(taggingPreference()).toBeNull();
  });

  it('saves and clears source order and matching mode independently on submission', async () => {
    const user = userEvent.setup();
    const catalogs = ['musicbrainz', 'discogs', 'netease'];
    const { api, created, taggingPreference, taggingPreferenceReads } = renderApp(catalogs);
    await openTagging(user);
    await user.click(screen.getByRole('checkbox', { name: 'Remember sources and order' }));
    expect(rememberMode()).not.toBeChecked();
    await user.click(screen.getByRole('radio', { name: 'Relaxed' }));
    await user.click(rememberMode());
    await chooseCatalog(user, 'NetEase Cloud Music');
    await user.click(screen.getByRole('button', { name: 'Move NetEase Cloud Music earlier' }));
    await user.click(screen.getByRole('button', { name: 'Move NetEase Cloud Music earlier' }));
    await user.click(screen.getByRole('checkbox', { name: 'Lyrics' }));
    await user.click(screen.getByRole('checkbox', { name: 'Overwrite existing tags' }));
    await user.click(screen.getByRole('checkbox', { name: 'Prefer cached source data' }));
    expect(taggingPreference()).toBeNull();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([expect.objectContaining({
      kind: 'tag',
      remember_sources: true,
      remember_match_mode: true,
      tagging: expect.objectContaining({ catalogs: ['netease', 'musicbrainz', 'discogs'], match_mode: 'relaxed', overwrite: true, prefer_cache: false }),
    })]));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Start tagging' })).not.toBeInTheDocument());
    expect(taggingPreference()).toEqual(['netease', 'musicbrainz', 'discogs']);
    expect(taggingPreferenceReads()).toBe(1);

    await openTagging(user);
    expect(taggingPreferenceReads()).toBe(2);
    expect(screen.getAllByRole('button', { name: /^Remove / }).map((button) => button.getAttribute('aria-label'))).toEqual([
      'Remove NetEase Cloud Music', 'Remove MusicBrainz', 'Remove Discogs',
    ]);
    expect(screen.getByRole('checkbox', { name: 'Remember sources and order' })).toBeChecked();
    expect(rememberMode()).toBeChecked();
    expect(screen.getByRole('radio', { name: 'Relaxed' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Select all fields' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Prefer cached source data' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Overwrite existing tags' })).not.toBeChecked();
    await user.click(screen.getByRole('checkbox', { name: 'Remember sources and order' }));
    expect(taggingPreference()).toEqual(['netease', 'musicbrainz', 'discogs']);
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created[1]).toMatchObject({ remember_sources: false, remember_match_mode: true }));
    expect(taggingPreference()).toBeNull();
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Start tagging' })).not.toBeInTheDocument());

    await openTagging(user);
    expect(screen.getByRole('checkbox', { name: 'Remember sources and order' })).not.toBeChecked();
    expect(rememberMode()).toBeChecked();
    await user.click(rememberMode());
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created[2]).toMatchObject({ remember_match_mode: false, tagging: { match_mode: 'relaxed' } }));
    expect(created[2]).not.toHaveProperty('remember_sources');
    expect((await api.getTaggingPreferences()).match_mode ?? null).toBeNull();
  });

  it('saves a reordered list again when the remembered sources stay selected', async () => {
    const user = userEvent.setup();
    const { created, taggingPreference } = renderApp(['musicbrainz', 'discogs'], undefined, { taggingPreference: ['musicbrainz', 'discogs'] });

    await openTagging(user);
    await user.click(screen.getByRole('button', { name: 'Move Discogs earlier' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([expect.objectContaining({ remember_sources: true })]));
    expect(taggingPreference()).toEqual(['discogs', 'musicbrainz']);
  });

  it('keeps the saved source and mode preferences when the form is cancelled or the job fails', async () => {
    const user = userEvent.setup();
    const { api, created, taggingPreference } = renderApp(['musicbrainz', 'netease'], undefined, {
      createFailure: new ApiError(500, 'internal', 'Boom'),
      taggingMatchMode: 'relaxed',
      taggingPreference: ['netease'],
    });

    await openTagging(user);
    await waitFor(() => expect(screen.getByRole('radio', { name: 'Relaxed' })).toBeChecked());
    await user.click(screen.getByRole('radio', { name: 'Strict' }));
    await user.click(screen.getByRole('checkbox', { name: 'Remember sources and order' }));
    await user.click(rememberMode());
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(created).toHaveLength(0);
    expect(taggingPreference()).toEqual(['netease']);

    await openTagging(user);
    await waitFor(() => expect(screen.getByRole('radio', { name: 'Relaxed' })).toBeChecked());
    await user.click(screen.getByRole('radio', { name: 'Strict' }));
    const rememberOrder = screen.getByRole('checkbox', { name: 'Remember sources and order' });
    expect(rememberOrder).toBeChecked();
    expect(rememberMode()).toBeChecked();
    await user.click(rememberOrder);
    await user.click(rememberMode());
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expect(created).toMatchObject([{ remember_sources: false, remember_match_mode: false, tagging: { match_mode: 'strict' } }]);
    expect(taggingPreference()).toEqual(['netease']);
    expect((await api.getTaggingPreferences()).match_mode).toBe('relaxed');
  });

  it('runs with default sources when the preference cannot be read and never clears it unasked', async () => {
    const user = userEvent.setup();
    const { created } = renderApp(['musicbrainz'], undefined, { taggingPreferenceFailure: new ApiError(500, 'internal', 'Boom') });

    await openTagging(user);
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created).toEqual([{ kind: 'tag', directory: '', tagging: defaultTaggingOptions() }]));
  });

  it('records an explicit choice made while the preference could not be read', async () => {
    const user = userEvent.setup();
    const { created } = renderApp(['musicbrainz'], undefined, { taggingPreferenceFailure: new ApiError(500, 'internal', 'Boom') });

    await openTagging(user);
    await user.click(screen.getByRole('checkbox', { name: 'Remember sources and order' }));
    await user.click(rememberMode());
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created).toEqual([expect.objectContaining({ remember_sources: true, remember_match_mode: true })]));
  });

  it('shows an unavailable remembered source and allows it to be removed', async () => {
    const user = userEvent.setup();
    const { created } = renderApp(['musicbrainz'], undefined, { taggingPreference: ['discogs'] });

    await openTagging(user);
    expect(await screen.findByRole('alert')).toHaveTextContent('Unavailable sources: Discogs.');
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();

    await user.click(screen.getByRole('button', { name: 'Remove Discogs' }));
    expect(screen.getByText('Choose at least one source.')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeDisabled();
    await chooseCatalog(user, 'MusicBrainz');
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([expect.objectContaining({ tagging: defaultTaggingOptions(), remember_sources: true })]));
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

it('keeps edits across a delayed preference read and resets memory choices when loading a copy', async () => {
  let respond!: (preferences: TaggingPreferences) => void;
  const delayed = new Promise<TaggingPreferences>((resolve) => { respond = resolve; });
  const { api } = createFakeApi({ jobs: [], items: {}, refinement: { catalogs: ['musicbrainz', 'discogs'] } });
  const read = vi.spyOn(api, 'getTaggingPreferences').mockReturnValueOnce(delayed)
    .mockResolvedValue({ catalogs: ['musicbrainz'], match_mode: 'strict' });
  const { result } = renderHook(() => useTaggingOptions(true), {
    wrapper: ({ children }) => <Providers api={api}>{children}</Providers>,
  });
  expect(result.current.rememberPending).toBe(true);
  act(() => result.current.onChange({ ...result.current.value, match_mode: 'relaxed', overwrite: true }));
  await act(async () => respond({ catalogs: ['discogs', 'musicbrainz'], match_mode: 'strict' }));
  await waitFor(() => expect(result.current.isValid).toBe(true));
  expect(result.current.value).toMatchObject({ catalogs: ['discogs', 'musicbrainz'], match_mode: 'relaxed', overwrite: true });
  expect(result.current.rememberRequest).toEqual({ remember_sources: true, remember_match_mode: true });

  const copy: TaggingOptions = { ...defaultTaggingOptions(), catalogs: ['netease'], match_mode: 'relaxed' };
  act(() => result.current.load(copy));
  expect(result.current.value).toEqual(copy);
  expect(result.current.value.catalogs).not.toBe(copy.catalogs);
  expect(result.current.isValid).toBe(false);
  expect(result.current.rememberSources).toBe(false);
  expect(result.current.rememberMode.checked).toBe(false);
  expect(result.current.rememberRequest).toEqual({});
  act(() => result.current.rememberMode.onChange(true));
  expect(result.current.rememberRequest).toEqual({ remember_match_mode: true });
  expect(read).toHaveBeenCalledTimes(1);

  act(() => result.current.load(undefined));
  await waitFor(() => expect(result.current.isValid).toBe(true));
  expect(result.current.value).toEqual(defaultTaggingOptions());
  expect(result.current.rememberRequest).toEqual({ remember_sources: true, remember_match_mode: true });
  expect(read).toHaveBeenCalledTimes(2);
});
