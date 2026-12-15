import { createInstance } from 'i18next';
import { describe, expect, it } from 'vitest';
import { en } from './en';
import { languageNames, preferredLanguage } from './index';

describe('language preferences', () => {
  it.each([
    ['fr', ['de-DE'], 'fr'],
    ['removed', ['ar', 'ja-JP'], 'ja'],
    [null, ['zh-Hant-CN'], 'zh-TW'],
    [null, ['zh-HK'], 'zh-TW'],
    [null, ['zh-Hans-TW'], 'zh-CN'],
    [null, ['zh-SG'], 'zh-CN'],
    [null, ['pt-PT'], 'pt-BR'],
    [null, ['en-GB', 'hi-IN'], 'en'],
    [null, ['bad_locale', 'id-ID'], 'id'],
    [null, ['ar-EG'], 'en'],
  ] as const)('selects %s / %j as %s', (saved, browser, expected) => {
    expect(preferredLanguage(saved, browser)).toBe(expected);
  });
});

function flatten(messages: Record<string, unknown>, prefix = ''): Record<string, string> {
  const leaves: Record<string, string> = {};
  for (const [key, value] of Object.entries(messages)) {
    const path = prefix + key;
    if (typeof value === 'string') leaves[path] = value;
    else if (value && typeof value === 'object') Object.assign(leaves, flatten(value as Record<string, unknown>, path + '.'));
    else throw new Error(`Invalid translation: ${path}`);
  }
  return leaves;
}

const files = import.meta.glob<Record<string, unknown>>('./locales/*.json', { import: 'default' });
const source = flatten(en);
const tokens = (message: string) => (message.match(/\{\{[^{}]+\}\}|\{[a-zA-Z_]\w*\}/g) ?? []).sort();
const catalogs = [
  ['en', async () => en],
  ...Object.entries(files).map(([path, load]) => [path.split('/').pop()!.replace('.json', ''), load] as const),
] as const;

describe('translation catalogs', () => {
  it('ships precisely the locales in the language menu', () => {
    expect(Object.keys(files).sort()).toEqual(Object.keys(languageNames).filter((locale) => locale !== 'en')
      .map((locale) => `./locales/${locale}.json`).sort());
  });

  it.each(Object.entries(files))('%s covers all messages, plural forms and placeholders', async (path, load) => {
    const locale = path.split('/').pop()!.replace('.json', '');
    const expected = { ...source };
    const pluralForms = new Intl.PluralRules(locale).resolvedOptions().pluralCategories;
    for (const [key, message] of Object.entries(source)) {
      if (!key.endsWith('_other')) continue;
      const stem = key.slice(0, -'_other'.length);
      for (const form of pluralForms) expected[`${stem}_${form}`] ??= message;
    }
    const actual = flatten(await load());
    expect(Object.keys(actual).sort()).toEqual(Object.keys(expected).sort());
    for (const [key, message] of Object.entries(actual)) {
      expect(message.trim(), key).not.toBe('');
      expect(tokens(message), key).toEqual(tokens(expected[key]!));
    }
  });

  it.each(catalogs)('%s renders interpolated text and locale-formatted counts', async (locale, load) => {
    const i18n = createInstance();
    await i18n.init({
      lng: locale,
      fallbackLng: false,
      resources: { [locale]: { translation: await load() } },
      interpolation: { escapeValue: false },
    });

    for (const [key, name] of [
      ['tagging.removeCatalog', 'Music & Brainz'],
      ['viewer.open', 'Artist & Band.flac'],
    ] as const) {
      const label = i18n.t(key, { name });
      expect(label, key).toContain(name);
      expect(label, key).not.toContain('{{');
    }
    const folder = 'Incoming/Jazz';
    const parent = 'Incoming & Archive';
    const scope = i18n.t('folderAutomation.scope.parentPreview', { folder, parent });
    expect(scope).toContain(folder);
    expect(scope).toContain(parent);
    expect(scope).not.toContain('{{');

    const count = 1234;
    const formatted = new Intl.NumberFormat(locale).format(count);
    const result = i18n.t('jobControl.providerWait', { provider: 'Discogs', time: '14:30', count });
    const workWait = i18n.t('jobControl.waitingForFields', { fields: 'Album & title', count });
    const grace = i18n.t('folderAutomation.graceSummary', { seconds: count });
    expect(result).toContain('Discogs');
    expect(result).toContain('14:30');
    expect(result).toContain(formatted);
    expect(workWait).toContain('Album & title');
    expect(workWait).toContain(formatted);
    expect(grace).toContain(formatted);
    expect(result + workWait + grace).not.toContain('{{');

    for (const key of [
      'musicArchive.scopeLabel',
      'musicArchive.scopeMode.full',
      'musicArchive.scopeMode.database',
      'musicArchive.scopeMode.scan',
      'musicArchive.scopeHelp.full',
      'musicArchive.scopeHelp.database',
      'musicArchive.scopeHelp.scan',
      'musicArchive.scopeTargets',
      'musicArchive.scopeExtras',
      'musicArchive.automationRunScope',
      'musicArchive.automationDiscoveryScope',
      'reasons.archive_mapping_ambiguous',
      'reasons.archive_mapping_unverified',
      'reasons.archive_mapping_different',
      'reasons.archive_already_mapped',
      'reasons.archive_unknown_target',
      'newJob.kindDescription.group_albums',
      'groupAlbums.releaseModeNotes.link',
      'groupAlbums.releaseModeNotes.copy',
      'fileOrganization.audioPolicy',
    ]) {
      expect(i18n.t(key), key).not.toMatch(/\.lrc\b/i);
    }
    const deletion = i18n.t('duplicates.delete.summary', { audio: 2, lyrics: count });
    expect(deletion).toContain(formatted);
    expect(deletion).toContain(new Intl.NumberFormat(locale).format(2));
    const lyricBytes = i18n.t('duplicates.lyricsBytes', { size: count });
    expect(lyricBytes).toContain(formatted);
    expect(i18n.t('duplicates.scanLyrics', { summary: lyricBytes })).toContain(lyricBytes);
    expect(i18n.t('duplicates.libraryLyrics', { summary: lyricBytes })).toContain(lyricBytes);

    for (const count of [0, 1, 1234]) {
      const schedules = i18n.t('folderAutomation.scheduleCount', { count });
      expect(schedules).toContain(new Intl.NumberFormat(locale).format(count));
      expect(schedules).not.toContain('{{');
    }
  });
});
