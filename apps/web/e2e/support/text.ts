import { readFileSync } from 'node:fs';
import { editorMessages } from '../../src/features/console/editor/messages.ts';
import { en } from '../../src/i18n/en.ts';

type Variables = Record<string, string | number>;

function find(root: unknown, key: string): string | undefined {
  let node = root;
  for (const part of key.split('.')) {
    if (typeof node !== 'object' || node === null) {
      return undefined;
    }
    node = (node as Record<string, unknown>)[part];
  }
  return typeof node === 'string' ? node : undefined;
}

let locale = 'en';

/** Makes `text` resolve in another language until it is called again with `en`. Locale files are read once. */
export function useLocale(next: string): void {
  locale = next;
}

const catalogs = new Map<string, unknown>();

function catalog(language: string): unknown {
  if (!catalogs.has(language)) {
    const file = new URL(`../../src/i18n/locales/${language}.json`, import.meta.url);
    catalogs.set(language, JSON.parse(readFileSync(file, 'utf8')));
  }
  return catalogs.get(language);
}

/** The runtime catalog merges the editor messages over the language catalog. The editor's keys win, and English fills gaps. */
function lookup(key: string): string | undefined {
  const own = locale === 'en' ? undefined : find((editorMessages as Record<string, unknown>)[locale], key) ?? find(catalog(locale), key);
  return own ?? find(editorMessages.en, key) ?? find(en, key);
}

/**
 * The English text of a catalog key, so specs name controls the way the UI does and follow copy changes.
 * Plural keys resolve to their `_one` or `_other` form by `count`. A missing key fails the spec with the key.
 */
export function text(key: string, variables: Variables = {}): string {
  const count = variables.count;
  const plural = typeof count === 'number' ? (count === 1 ? `${key}_one` : `${key}_other`) : undefined;
  const template = (plural === undefined ? undefined : lookup(plural)) ?? lookup(key);
  if (template === undefined) {
    throw new Error(`The English catalog has no text for "${key}".`);
  }
  return template.replace(/\{\{\s*(\w+)(?:,\s*number)?\s*\}\}/g, (_match, name: string) => {
    const value = variables[name];
    if (value === undefined) {
      throw new Error(`"${key}" needs the variable "${name}".`);
    }
    return typeof value === 'number' ? value.toLocaleString('en') : value;
  });
}

export const folderText = (directory: string) => (directory === '' ? text('directoryPicker.root') : `/${directory}`);
