import i18next, { type BackendModule } from 'i18next';
import { initReactI18next } from 'react-i18next';
import { editorMessages, type EditorMessages } from '../features/console/editor/messages';
import { en, type Messages } from './en';

/** Merges a feature's messages into a catalog. The feature's keys win over the catalog's. */
function withFeatureMessages<T extends object>(catalog: T, feature: EditorMessages): T {
  const merged: Record<string, unknown> = { ...(catalog as Record<string, unknown>) };
  for (const [key, value] of Object.entries(feature)) {
    const existing = merged[key];
    merged[key] = typeof value === 'object' && typeof existing === 'object' && existing !== null
      ? withFeatureMessages(existing as object, value)
      : value;
  }
  return merged as T;
}

export const DEFAULT_LANGUAGE = 'en';
const LANGUAGE_KEY = 'musicdrawer.language';

export const languageNames = {
  en: 'English',
  'zh-CN': '简体中文',
  'zh-TW': '繁體中文',
  ja: '日本語',
  ko: '한국어',
  es: 'Español',
  fr: 'Français',
  de: 'Deutsch',
  'pt-BR': 'Português (Brasil)',
  it: 'Italiano',
  ru: 'Русский',
  hi: 'हिन्दी',
  id: 'Bahasa Indonesia',
} as const;

export type Language = keyof typeof languageNames;

export function isLanguage(value: string): value is Language {
  return Object.hasOwn(languageNames, value);
}

export function preferredLanguage(saved: string | null, browserLanguages: readonly string[]): Language {
  if (saved && isLanguage(saved)) return saved;
  for (const tag of browserLanguages) {
    try {
      const locale = new Intl.Locale(tag);
      if (locale.language === 'zh') return locale.maximize().script === 'Hant' ? 'zh-TW' : 'zh-CN';
      if (locale.language === 'pt') return 'pt-BR';
      if (isLanguage(locale.language)) return locale.language;
    } catch {
      // Continue to the next browser preference if a tag is malformed.
    }
  }
  return DEFAULT_LANGUAGE;
}

function initialLanguage(): Language {
  let saved: string | null = null;
  try {
    saved = window.localStorage.getItem(LANGUAGE_KEY);
  } catch {
    // Browser preferences still work when storage is unavailable.
  }
  return preferredLanguage(saved, navigator.languages.length ? navigator.languages : [navigator.language]);
}

const catalogs = import.meta.glob<Messages>('./locales/*.json', { import: 'default' });
const backend: BackendModule = {
  type: 'backend',
  callbackApi: false,
  init() {},
  async read(language) {
    const load = catalogs[`./locales/${language}.json`];
    if (!load) throw new Error(`Missing translation catalog for ${language}`);
    return withFeatureMessages(await load(), editorMessages[language as Language]);
  },
};

export const appI18n = i18next.createInstance();
appI18n.on('languageChanged', () => {
  document.documentElement.lang = appI18n.resolvedLanguage ?? DEFAULT_LANGUAGE;
});
export const languageReady = appI18n.use(backend).use(initReactI18next).init({
  lng: initialLanguage(),
  fallbackLng: DEFAULT_LANGUAGE,
  supportedLngs: Object.keys(languageNames),
  resources: { en: { translation: withFeatureMessages(en, editorMessages.en) } },
  partialBundledLanguages: true,
  load: 'currentOnly',
  interpolation: { escapeValue: false },
  returnNull: false,
  initAsync: false,
});

export function setLanguage(language: Language) {
  void appI18n.changeLanguage(language);
  try {
    window.localStorage.setItem(LANGUAGE_KEY, language);
  } catch {
    // The choice still applies to the current session.
  }
}
