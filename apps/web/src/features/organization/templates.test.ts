import { describe, expect, it } from 'vitest';
import { DEFAULT_RENAME_OPTIONS, insertField, parseStoredOptions, validateTemplate } from './templates';

describe('validateTemplate', () => {
  it('accepts the default templates', () => {
    expect(validateTemplate(DEFAULT_RENAME_OPTIONS.album_template)).toBeNull();
    expect(validateTemplate(DEFAULT_RENAME_OPTIONS.loose_template)).toBeNull();
  });

  it.each([
    ['', { code: 'empty' }],
    ['   ', { code: 'empty' }],
    ['plain', { code: 'noField' }],
    ['{genre} - {title}', { code: 'unknownField', field: '{genre}' }],
    ['{title', { code: 'unbalanced' }],
    ['{title}}', { code: 'unbalanced' }],
    ['{artist}/{title}', { code: 'pathSeparator' }],
    ['{artist}\\{title}', { code: 'pathSeparator' }],
  ])('rejects %j', (template, expected) => {
    expect(validateTemplate(template)).toEqual(expected);
  });
});

describe('insertField', () => {
  it('replaces the selection and reports the caret', () => {
    expect(insertField('{track} - x', 'title', 11, 11)).toEqual({ value: '{track} - x{title}', caret: 18 });
    expect(insertField('{track} - x', 'artist', 0, 7)).toEqual({ value: '{artist} - x', caret: 8 });
  });
});

describe('parseStoredOptions', () => {
  it('falls back to defaults for missing or malformed values', () => {
    expect(parseStoredOptions(undefined)).toEqual(DEFAULT_RENAME_OPTIONS);
    expect(parseStoredOptions('not json')).toEqual(DEFAULT_RENAME_OPTIONS);
    expect(parseStoredOptions('{"album_template":1}')).toEqual(DEFAULT_RENAME_OPTIONS);
  });

  it('reads stored templates', () => {
    expect(parseStoredOptions('{"album_template":"{title}","loose_template":"{artist}"}')).toEqual({
      album_template: '{title}',
      loose_template: '{artist}',
    });
  });
});
