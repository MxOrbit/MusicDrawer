import { describe, expect, it } from 'vitest';
import { languageNames } from '../../../i18n';
import { editorMessages, type EditorMessages } from './messages';

function flatten(messages: EditorMessages, prefix = ''): Record<string, string> {
  const leaves: Record<string, string> = {};
  for (const [key, value] of Object.entries(messages)) {
    if (typeof value === 'string') leaves[prefix + key] = value;
    else Object.assign(leaves, flatten(value, `${prefix}${key}.`));
  }
  return leaves;
}

const tokens = (message: string) => (message.match(/\{\{[^{}]+\}\}/g) ?? []).sort();
const source = flatten(editorMessages.en);

describe('editor messages', () => {
  it('cover every language of the menu', () => {
    expect(Object.keys(editorMessages).sort()).toEqual(Object.keys(languageNames).sort());
  });

  it.each(Object.keys(languageNames))('%s has every message, plural form and placeholder', (locale) => {
    const expected = { ...source };
    const forms = new Intl.PluralRules(locale).resolvedOptions().pluralCategories;
    for (const [key, message] of Object.entries(source)) {
      if (!key.endsWith('_other')) continue;
      const stem = key.slice(0, -'_other'.length);
      for (const form of forms) expected[`${stem}_${form}`] ??= message;
    }
    const actual = flatten(editorMessages[locale as keyof typeof editorMessages]);
    expect(Object.keys(actual).sort()).toEqual(Object.keys(expected).sort());
    for (const [key, message] of Object.entries(actual)) {
      expect(message.trim(), key).not.toBe('');
      expect(tokens(message), key).toEqual(tokens(expected[key]!));
    }
  });
});
