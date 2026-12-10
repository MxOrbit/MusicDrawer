import { createInstance } from 'i18next';
import { expect, it } from 'vitest';
import { ApiError } from '../../api/errors';
import { en } from '../../i18n/en';
import { errorLabel, tagFieldLabel } from './labels';

it('translates missing tag labels and HTTP errors without a structured code', async () => {
  const translations = createInstance();
  await translations.init({
    lng: 'zh',
    fallbackLng: 'en',
    resources: {
      en: { translation: en },
      zh: { translation: { tagFields: { date: '日期', disc: '碟号' }, errors: { http: 'HTTP 错误 {{status}}' } } },
    },
  });

  expect(tagFieldLabel(translations.t, 'date')).toBe('日期');
  expect(tagFieldLabel(translations.t, 'disc')).toBe('碟号');
  expect(tagFieldLabel(translations.t, 'custom_field')).toBe('custom_field');
  expect(errorLabel(translations.t, new ApiError(502, null, 'Bad Gateway'))).toBe('HTTP 错误 502');
  expect(errorLabel(translations.t, new ApiError(400, 'invalid_template', 'Internal detail'))).toBe(en.errors.invalid_template);
});
