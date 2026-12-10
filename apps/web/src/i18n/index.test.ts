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
const tokens = (message: string) => (message.match(/\{\{[^{}]+\}\}|\{[a-z_]+\}/g) ?? []).sort();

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
});
