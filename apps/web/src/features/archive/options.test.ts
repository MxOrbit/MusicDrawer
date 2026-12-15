import { describe, expect, it } from 'vitest';
import {
  ARCHIVE_FIELDS,
  validateFilenameTemplate,
  validateFolderTemplate,
} from './options';

describe('template validation', () => {
  it('accepts every field the server supports in both templates', () => {
    for (const field of ARCHIVE_FIELDS) {
      expect(validateFolderTemplate(`{${field}}`)).toBeNull();
      expect(validateFilenameTemplate(`{${field}}`)).toBeNull();
    }
    expect(validateFolderTemplate('{artist}/{album}')).toBeNull();
  });

  it('accepts literal templates that the server accepts', () => {
    expect(validateFilenameTemplate('Archived')).toBeNull();
    expect(validateFolderTemplate('Singles/2020')).toBeNull();
  });

  it('rejects templates the server rejects', () => {
    expect(validateFolderTemplate('')).toEqual({ code: 'empty' });
    expect(validateFolderTemplate('{artist}/')).toEqual({ code: 'invalidFolder' });
    expect(validateFolderTemplate('../x')).toEqual({ code: 'invalidFolder' });
    expect(validateFolderTemplate('a\\b')).toEqual({ code: 'pathSeparator' });
    expect(validateFolderTemplate('{genre}')).toEqual({ code: 'unknownField', field: '{genre}' });
    expect(validateFolderTemplate('a:b')).toEqual({ code: 'unsafeCharacter' });
    expect(validateFilenameTemplate('a/b')).toEqual({ code: 'pathSeparator' });
    expect(validateFilenameTemplate(' . ')).toEqual({ code: 'empty' });
    expect(validateFilenameTemplate('{title')).toEqual({ code: 'unbalanced' });
  });

  it('rejects a folder name whose fixed text exceeds the byte limit', () => {
    expect(validateFolderTemplate('x'.repeat(255))).toBeNull();
    expect(validateFolderTemplate('x'.repeat(256))).toEqual({ code: 'tooLong' });
    expect(validateFolderTemplate('é'.repeat(128))).toEqual({ code: 'tooLong' });
    expect(validateFolderTemplate(`${'x'.repeat(200)}/${'y'.repeat(200)}`)).toBeNull();
    expect(validateFilenameTemplate('x'.repeat(300))).toBeNull();
  });
});
